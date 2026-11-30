//! The CI badge's adapters against a fake forge on 127.0.0.1 (a hand-rolled server on a
//! `TcpListener`, which records every request it gets, headers included) and against fake and
//! real `git` programs in temporary directories. Nothing here leaves the loopback interface,
//! and no name, host or repository in it is real: `forge.example.org`, `owner/fleet`.
//!
//! Skipped, with a message, when 127.0.0.1 cannot be bound (no loopback interface).

#![cfg(unix)]

mod common;

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use auspex_domain::ci::{CiState, Remote};
use auspex_domain::preflight::Upstream;
use auspex_effects::cache::GitParams;
use auspex_effects::forge::{self, BODY_CAP, Token, combined_status, read_token_file};
use auspex_effects::http::HttpClient;
use auspex_effects::nix::FlakeRef;
use auspex_effects::{CancellationToken, Cancelled};
use common::{
    OUTLIVES_PATIENT, PATIENT, Tools, assert_within, find_on_path, grown, in_nix_build, scaled,
    slack, tempdir, tools,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const TOKEN: &str = "tkn-4f9a1c0de2b7";
/// The deadline of every call that is not about a deadline. It was 5 s, and a core shared with
/// twelve busy loops gave the loopback server no turn for 5 s: `forge: no answer within 5000 ms`
/// (AUS-48). A call that answers returns the moment it does, so this costs nothing.
const T: Duration = PATIENT;

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    /// Header names lower-cased.
    headers: Vec<(String, String)>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
enum Reply {
    Status(u16, String),
    /// Never answers within [`OUTLIVES_PATIENT`] seconds: longer than any timeout here.
    Slow,
    /// Headers, then bytes for as long as the client reads.
    Endless,
    /// A redirect to another host, to see that the token does not follow it.
    Redirect(String),
}

struct Server {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn serve(route: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Option<Server> {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => {
            // The Nix sandbox has loopback; a skip there would be a false green.
            assert!(
                !in_nix_build(),
                "cannot bind 127.0.0.1 inside the Nix build: {e}"
            );
            eprintln!("SKIPPED: cannot bind 127.0.0.1 ({e}); no loopback here");
            return None;
        }
    };
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let route = Arc::new(route);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (log, route) = (log.clone(), route.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 65536 {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or("").split(' ');
                let seen = Seen {
                    method: first.next().unwrap_or("").to_owned(),
                    target: first.next().unwrap_or("").to_owned(),
                    headers: lines
                        .take_while(|l| !l.is_empty())
                        .filter_map(|l| l.split_once(':'))
                        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned()))
                        .collect(),
                };
                log.lock().unwrap().push(seen.clone());
                match route(&seen) {
                    Reply::Status(code, body) => {
                        let resp = format!(
                            "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                    Reply::Redirect(to) => {
                        let resp = format!(
                            "HTTP/1.1 301 X\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                             Connection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                    Reply::Slow => tokio::time::sleep(Duration::from_secs(OUTLIVES_PATIENT)).await,
                    Reply::Endless => {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                            .await;
                        let chunk = vec![b'a'; 65536];
                        while sock.write_all(&chunk).await.is_ok() {}
                    }
                }
            });
        }
    });
    Some(Server { addr, seen })
}

fn status_path() -> String {
    format!("/api/v1/repos/owner/fleet/commits/{SHA}/status")
}

/// A combined answer for `state`, with one status of that state.
fn combined(state: &str) -> String {
    serde_json::json!({
        "state": state,
        "sha": SHA,
        "total_count": 1,
        "statuses": [{
            "state": state,
            "context": "ci / build",
            "target_url": "https://ci.example.org/owner/fleet/actions/runs/12",
        }],
    })
    .to_string()
}

async fn ask(
    server: &Server,
    token: Option<&Token>,
    timeout: Duration,
) -> Result<Result<auspex_domain::ci::CiStatus, String>, Cancelled> {
    let client = HttpClient::new().unwrap();
    combined_status(
        &client,
        &server.url(),
        "owner/fleet",
        SHA,
        token,
        timeout,
        &CancellationToken::new(),
    )
    .await
}

fn token() -> Token {
    token_with(TOKEN)
}

fn token_with(text: &str) -> Token {
    let dir = tempdir();
    let path = dir.path().join("forge-token");
    fs::write(&path, format!("{text}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    read_token_file(&path).unwrap()
}

// ---------------------------------------------------------------------------------------
// The combined status
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn each_state_the_forge_can_answer_with() {
    for (body, want) in [
        (combined("success"), CiState::Success),
        (combined("failure"), CiState::Failure),
        (combined("error"), CiState::Failure),
        (combined("pending"), CiState::Pending),
        (
            r#"{"state":"","sha":"x","total_count":0,"statuses":null}"#.to_owned(),
            CiState::None,
        ),
    ] {
        let reply = body.clone();
        let Some(server) = serve(move |_| Reply::Status(200, reply.clone())).await else {
            return;
        };
        let answer = ask(&server, None, T).await.unwrap().unwrap();
        assert_eq!(answer.state, want, "{body}");
        if want == CiState::None {
            assert_eq!(answer.url, None);
        } else {
            assert_eq!(
                answer.url.as_deref(),
                Some("https://ci.example.org/owner/fleet/actions/runs/12")
            );
        }
        // One request per question, to the one path, a GET.
        let seen = server.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].method, "GET");
        assert_eq!(seen[0].target, status_path());
        assert_eq!(seen[0].header("accept"), Some("application/json"));
    }
}

#[tokio::test]
async fn the_token_is_sent_as_an_authorization_header_and_only_when_there_is_one() {
    let Some(server) = serve(|_| Reply::Status(200, combined("success"))).await else {
        return;
    };
    ask(&server, Some(&token()), T).await.unwrap().unwrap();
    ask(&server, None, T).await.unwrap().unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].header("authorization"),
        Some(format!("token {TOKEN}").as_str())
    );
    assert_eq!(seen[1].header("authorization"), None, "{:?}", seen[1]);
    // And it is in no part of the URL.
    assert!(!seen[0].target.contains(TOKEN), "{}", seen[0].target);
}

#[tokio::test]
async fn the_token_never_appears_in_an_answer_the_adapter_returns() {
    // A forge that echoes what it was sent, in the body, on every kind of failure.
    for code in [400, 401, 403, 404, 500, 502, 200] {
        let Some(server) = serve(move |seen| {
            let echoed = seen.header("authorization").unwrap_or("").to_owned();
            Reply::Status(
                code,
                format!(r#"{{"message":"bad credentials {echoed}","state":"{echoed}"}}"#),
            )
        })
        .await
        else {
            return;
        };
        let t = token();
        let answer = ask(&server, Some(&t), T).await.unwrap();
        let shown = format!("{answer:?} {t:?}");
        assert!(!shown.contains(TOKEN), "{code}: {shown}");
        // A 200 with no statuses behind its `state` contradicts itself too.
        assert!(answer.is_err(), "{code}: {answer:?}");
    }
}

/// Fix round 1, finding 1: a forge that reflects the credential must not get it into the badge
/// through a link either. The bare token (what `Authorization: token <x>` carries after the
/// prefix), the whole header value, a percent-encoded copy and a copy in another case-sensitive
/// position are all dropped; the state stays, and a clean link is still used.
#[tokio::test]
async fn a_forge_that_echoes_the_token_into_a_link_gets_no_link() {
    let reflected = [
        format!("https://ci.example.org/run?{TOKEN}"),
        format!("https://ci.example.org/{TOKEN}/run"),
        format!("https://ci.example.org/run?auth=token%20{TOKEN}"),
        // A percent-encoded copy of one character: the decoded link still holds the token.
        format!(
            "https://ci.example.org/run?{}",
            TOKEN.replacen('t', "%74", 1)
        ),
        format!("https://ci.example.org/run#{TOKEN}"),
    ];
    for link in reflected {
        let body = serde_json::json!({
            "state": "success", "total_count": 1,
            "statuses": [{"state": "success", "target_url": link}],
        })
        .to_string();
        let Some(server) = serve(move |_| Reply::Status(200, body.clone())).await else {
            return;
        };
        let t = token();
        let answer = ask(&server, Some(&t), T).await.unwrap().unwrap();
        assert_eq!(answer.state, CiState::Success, "{link}");
        assert_eq!(answer.url, None, "{link}");
        // And in nothing built from it.
        let badge = auspex_domain::ci::FleetCi::from_answer(SHA, Ok(answer));
        assert!(
            !serde_json::to_string(&badge).unwrap().contains(TOKEN),
            "{link}"
        );
    }
    // A clean link on another status is still used: only the reflecting one is dropped.
    let body = serde_json::json!({
        "state": "failure", "total_count": 2,
        "statuses": [
            {"state": "failure", "target_url": format!("https://ci.example.org/run?{TOKEN}")},
            {"state": "success", "target_url": "https://ci.example.org/owner/fleet/actions/runs/3"},
        ],
    })
    .to_string();
    let Some(server) = serve(move |_| Reply::Status(200, body.clone())).await else {
        return;
    };
    let answer = ask(&server, Some(&token()), T).await.unwrap().unwrap();
    assert_eq!(
        answer.url.as_deref(),
        Some("https://ci.example.org/owner/fleet/actions/runs/3")
    );
    // Without a token nothing was sent, so nothing can have been reflected, and the link stays.
    let body = serde_json::json!({
        "state": "success", "total_count": 1,
        "statuses": [{"state": "success", "target_url": format!("https://ci.example.org/run?{TOKEN}")}],
    })
    .to_string();
    let Some(server) = serve(move |_| Reply::Status(200, body.clone())).await else {
        return;
    };
    let answer = ask(&server, None, T).await.unwrap().unwrap();
    assert!(answer.url.is_some());
}

/// Hardening round, R2: the link guard also catches a copy the forge disguised: another case,
/// or percent-encoded more than once (decoded until nothing changes, up to a bound).
#[tokio::test]
async fn a_disguised_copy_of_the_token_in_a_link_is_dropped_too() {
    let once = TOKEN.replacen('t', "%74", 1);
    let twice = once.replace('%', "%25");
    let thrice = twice.replace('%', "%25");
    let four_times = thrice.replace('%', "%25");
    let disguised = [
        TOKEN.to_ascii_uppercase(),
        format!("{}{}", TOKEN[..4].to_ascii_uppercase(), &TOKEN[4..]),
        // Encoded twice and upper case at once.
        twice.to_ascii_uppercase(),
        twice,
        thrice,
        four_times,
    ];
    for copy in disguised {
        let link = format!("https://ci.example.org/run?x={copy}");
        let body = serde_json::json!({
            "state": "success", "total_count": 1,
            "statuses": [{"state": "success", "target_url": link}],
        })
        .to_string();
        let Some(server) = serve(move |_| Reply::Status(200, body.clone())).await else {
            return;
        };
        let answer = ask(&server, Some(&token()), T).await.unwrap().unwrap();
        assert_eq!(answer.state, CiState::Success, "{link}");
        assert_eq!(answer.url, None, "{link}");
    }
}

/// Hardening round, R1: every reason `combined_status` returns goes through the token guard, not
/// only the link. The reasons are fixed text, so the way to show it end to end is a token that is
/// itself a word in them (here "refused"): the guard then replaces the reason, and nothing else
/// would.
#[tokio::test]
async fn every_reason_goes_through_the_token_guard() {
    let Some(server) = serve(|_| Reply::Status(401, "{}".to_owned())).await else {
        return;
    };
    let plain = ask(&server, Some(&token()), T).await.unwrap().unwrap_err();
    assert!(plain.contains("refused the token"), "{plain}");
    let guarded = ask(&server, Some(&token_with("refused")), T)
        .await
        .unwrap()
        .unwrap_err();
    assert!(!guarded.contains("refused"), "{guarded}");
    assert!(
        guarded.starts_with("forge: ") && guarded.contains("not shown"),
        "{guarded}"
    );
    // Without a token there is nothing to guard.
    let anonymous = ask(&server, None, T).await.unwrap().unwrap_err();
    assert!(anonymous.contains("wants a token"), "{anonymous}");
}

#[tokio::test]
async fn a_401_and_a_404_say_what_to_check() {
    let Some(server) = serve(|seen| {
        if seen.target.contains("/repos/owner/fleet/") {
            Reply::Status(401, r#"{"message":"token is required"}"#.to_owned())
        } else {
            Reply::Status(404, String::new())
        }
    })
    .await
    else {
        return;
    };
    let with = ask(&server, Some(&token()), T).await.unwrap().unwrap_err();
    assert!(
        with.contains("refused the token") && with.contains("forge.token_file"),
        "{with}"
    );
    let without = ask(&server, None, T).await.unwrap().unwrap_err();
    assert!(
        without.contains("wants a token") && without.contains("forge.token_file"),
        "{without}"
    );

    // Forgejo answers 403 for a token that lacks the scope: the same advice as for a 401.
    let Some(scope) = serve(|_| Reply::Status(403, "{}".to_owned())).await else {
        return;
    };
    let why = ask(&scope, Some(&token()), T).await.unwrap().unwrap_err();
    assert!(
        why.contains("refused the token")
            && why.contains("HTTP 403")
            && why.contains("forge.token_file"),
        "{why}"
    );

    let Some(missing) = serve(|_| Reply::Status(404, "{}".to_owned())).await else {
        return;
    };
    let why = ask(&missing, None, T).await.unwrap().unwrap_err();
    assert!(
        why.contains("HTTP 404") && why.contains("forge.repo"),
        "{why}"
    );

    let Some(down) = serve(|_| Reply::Status(503, "busy".to_owned())).await else {
        return;
    };
    let why = ask(&down, None, T).await.unwrap().unwrap_err();
    assert!(why.contains("HTTP 503"), "{why}");
    assert!(!why.contains("busy"), "{why}");
}

#[tokio::test]
async fn a_redirect_is_not_followed_and_the_token_goes_nowhere_else() {
    let Some(elsewhere) = serve(|_| Reply::Status(200, combined("success"))).await else {
        return;
    };
    let target = format!("{}{}", elsewhere.url(), status_path());
    let Some(server) = serve(move |_| Reply::Redirect(target.clone())).await else {
        return;
    };
    let why = ask(&server, Some(&token()), T).await.unwrap().unwrap_err();
    assert!(why.contains("redirect"), "{why}");
    assert!(elsewhere.seen().is_empty(), "{:?}", elsewhere.seen());
}

#[tokio::test]
async fn a_slow_forge_times_out_with_a_reason() {
    let Some(server) = serve(|_| Reply::Slow).await else {
        return;
    };
    // The forge would answer after `OUTLIVES_PATIENT` seconds, so a product that ignored its
    // deadline returns after that (or with another reason) and not with this one; a loaded
    // machine only makes the answer late, which the bound below allows for and no more.
    let deadline = Duration::from_millis(300);
    let began = Instant::now();
    let why = ask(&server, None, deadline).await.unwrap().unwrap_err();
    let took = began.elapsed();
    assert!(why.contains("no answer within 300 ms"), "{why}");
    assert!(took < PATIENT, "the call waited for the forge: {took:?}");
    assert_within(took, deadline + slack(), "a forge that never answers");
}

#[tokio::test]
async fn a_huge_answer_is_refused_at_the_cap_and_an_endless_one_stops() {
    // Over the cap with a Content-Length: refused while it is read.
    let big = format!(r#"{{"state":"success","pad":"{}"}}"#, "a".repeat(BODY_CAP));
    let Some(server) = serve(move |_| Reply::Status(200, big.clone())).await else {
        return;
    };
    let why = ask(&server, None, T).await.unwrap().unwrap_err();
    assert!(why.contains("larger than"), "{why}");

    // No length at all and no end: the read stops at the cap instead of filling memory.
    let Some(endless) = serve(|_| Reply::Endless).await else {
        return;
    };
    let began = Instant::now();
    let why = ask(&endless, None, T).await.unwrap().unwrap_err();
    // A read that went on to the call's deadline would say "no answer within", not this.
    assert!(why.contains("larger than"), "{why}");
    assert_within(
        began.elapsed(),
        scaled(Duration::from_secs(4)),
        "an endless answer stops at the cap",
    );
}

#[tokio::test]
async fn malformed_answers_are_errors() {
    for body in [
        "",
        "<html>login</html>",
        "{}",
        r#"{"state":"flaky","total_count":1,"statuses":[{}]}"#,
    ] {
        let reply = body.to_owned();
        let Some(server) = serve(move |_| Reply::Status(200, reply.clone())).await else {
            return;
        };
        let why = ask(&server, None, T).await.unwrap().unwrap_err();
        assert!(why.starts_with("forge: "), "{body}: {why}");
    }
}

#[tokio::test]
async fn a_dead_forge_is_a_reason_not_a_hang() {
    // Bind and drop: nothing listens there now.
    let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
        eprintln!("SKIPPED: no loopback");
        return;
    };
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let client = HttpClient::new().unwrap();
    let why = combined_status(
        &client,
        &format!("http://{addr}"),
        "owner/fleet",
        SHA,
        None,
        T,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.starts_with("forge: "), "{why}");
}

#[tokio::test]
async fn a_cancelled_question_returns_cancelled() {
    let Some(server) = serve(|_| Reply::Slow).await else {
        return;
    };
    let cancel = CancellationToken::new();
    let client = HttpClient::new().unwrap();
    let canceller = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        })
    };
    let answer =
        combined_status(&client, &server.url(), "owner/fleet", SHA, None, T, &cancel).await;
    assert_eq!(answer, Err(Cancelled));
    canceller.await.unwrap();
}

#[tokio::test]
async fn the_token_is_refused_over_plain_http_to_another_host_before_any_connection() {
    let client = HttpClient::new().unwrap();
    let t = token();
    let why = combined_status(
        &client,
        "http://forge.example.org",
        "owner/fleet",
        SHA,
        Some(&t),
        T,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.contains("plain http"), "{why}");
    assert!(!why.contains(TOKEN), "{why}");
}

// ---------------------------------------------------------------------------------------
// The token file, through the public function
// ---------------------------------------------------------------------------------------

#[test]
fn token_file_permission_refusals() {
    let dir = tempdir();
    let write = |name: &str, mode: u32| -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, format!("{TOKEN}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    };
    assert!(read_token_file(&write("ok-600", 0o600)).is_ok());
    assert!(read_token_file(&write("ok-400", 0o400)).is_ok());
    for (name, mode) in [
        ("group-read", 0o640),
        ("world-read", 0o604),
        ("both", 0o644),
        ("group-write", 0o620),
    ] {
        let why = read_token_file(&write(name, mode)).unwrap_err();
        assert!(
            why.contains("accessible to group or others"),
            "{name}: {why}"
        );
        assert!(why.contains(&format!("{mode:04o}")), "{name}: {why}");
        assert!(!why.contains(TOKEN), "{name}: {why}");
    }
}

// ---------------------------------------------------------------------------------------
// HEAD of the fleet checkout
// ---------------------------------------------------------------------------------------

fn git_params(program: &Path) -> GitParams<'_> {
    let mut p = GitParams::new();
    p.program = program.as_os_str();
    p.timeout = PATIENT;
    p.read_timeout = PATIENT;
    p
}

/// A fake git that answers by subcommand and records every call's argv.
fn fake_git(t: &Tools, dir: &Path, rev_parse: &str, status: &str, remote: &str) -> PathBuf {
    t.script(
        dir,
        "git",
        &format!(
            "printf '%s\\n' \"$@\" >> '@dir@/git-argv'\n\
             printf -- '--\\n' >> '@dir@/git-argv'\n\
             case \" $* \" in\n\
               *\" config \"*) printf 'core.bare\\\\0'; exit 0;;\n\
               *\" rev-parse \"*) {rev_parse};;\n\
               *\" status \"*) {status};;\n\
               *\" remote \"*) {remote};;\n\
               *) echo unexpected >&2; exit 9;;\n\
             esac"
        ),
    )
}

fn local(dir: &Path) -> FlakeRef {
    FlakeRef::new(dir.to_str().unwrap()).unwrap()
}

#[tokio::test]
async fn head_reads_the_commit_the_upstream_and_the_origin() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = fake_git(
        &t,
        dir.path(),
        &format!("printf '{SHA}\\n'"),
        "printf '## main...origin/main [ahead 1, behind 2]\\0 M flake.nix\\0'",
        "printf 'https://user:s3cr3t-pw@forge.example.org/owner/fleet.git\\n'",
    );
    let head = forge::head(
        &git_params(&program),
        &local(dir.path()),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(head.commit, SHA);
    assert_eq!(
        head.upstream,
        Upstream::Tracking {
            name: "origin/main".to_owned(),
            ahead: 1,
            behind: 2
        }
    );
    assert_eq!(
        head.origin,
        Some(Ok(Remote {
            host: "forge.example.org".to_owned(),
            repo: "owner/fleet".to_owned()
        }))
    );
    // The password in the remote went no further than the parser.
    assert!(!format!("{head:?}").contains("s3cr3t-pw"), "{head:?}");
    // Read-only, hardened git: the cache module's hardening on each command.
    let argv = fs::read_to_string(dir.path().join("git-argv")).unwrap();
    assert!(
        argv.contains("rev-parse\n--verify\n--quiet\nHEAD^{commit}\n"),
        "{argv}"
    );
    assert!(argv.contains("remote\nget-url\norigin\n"), "{argv}");
    assert!(argv.contains("-c\ncore.fsmonitor=false\n"), "{argv}");
}

#[tokio::test]
async fn the_origin_is_not_read_when_forge_repo_is_configured() {
    let Some(t) = tools(&["cat"]) else { return };
    let dir = tempdir();
    let program = fake_git(
        &t,
        dir.path(),
        &format!("printf '{SHA}\\n'"),
        "printf '## main...origin/main\\0'",
        "echo remote must not be asked >&2; exit 9",
    );
    let head = forge::head(
        &git_params(&program),
        &local(dir.path()),
        false,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(head.origin, None);
    let argv = fs::read_to_string(dir.path().join("git-argv")).unwrap();
    assert!(!argv.contains("remote"), "{argv}");
}

#[tokio::test]
async fn a_missing_or_odd_origin_is_an_answer_not_a_failure() {
    let Some(t) = tools(&["cat"]) else { return };
    for (remote, why) in [
        (
            "echo 'error: No such remote origin' >&2; exit 2",
            "no origin remote",
        ),
        ("printf '/srv/git/fleet.git\\n'", "not an ssh or https"),
        (
            "printf 'ssh://git@forge.example.org/a/b/c.git\\n'",
            "not owner/name",
        ),
    ] {
        let dir = tempdir();
        let program = fake_git(
            &t,
            dir.path(),
            &format!("printf '{SHA}\\n'"),
            "printf '## main\\0'",
            remote,
        );
        let head = forge::head(
            &git_params(&program),
            &local(dir.path()),
            true,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        let origin = head.origin.expect("asked").unwrap_err();
        assert!(origin.contains(why), "{remote}: {origin}");
    }
}

/// Fix round 1, finding 5: only git's own "no such remote" (exit 2) is "no origin remote". A
/// timeout, too much output or any other failure says it could not be read, with git's reason.
#[tokio::test]
async fn an_origin_that_could_not_be_read_is_not_a_missing_one() {
    let Some(t) = tools(&["cat", "sleep", "mkfifo"]) else {
        return;
    };
    for (remote, want, not) in [
        (
            "echo 'error: No such remote origin' >&2; exit 2",
            "no origin remote",
            "could not read",
        ),
        (
            "echo 'fatal: bad config line 3' >&2; exit 128",
            "could not read the origin remote",
            "no origin remote",
        ),
        (
            "echo 'boom' >&2; exit 1",
            "could not read the origin remote",
            "no origin remote",
        ),
        (
            // More than the 4 KiB read for one URL.
            "@cat@ /dev/zero",
            "could not read the origin remote",
            "no origin remote",
        ),
    ] {
        let dir = tempdir();
        let program = fake_git(
            &t,
            dir.path(),
            &format!("printf '{SHA}\\n'"),
            "printf '## main\\0'",
            remote,
        );
        // Not about a deadline: patient, so that no loaded machine turns "exit 2" into a timeout.
        let head = forge::head(
            &git_params(&program),
            &local(dir.path()),
            true,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        let origin = head.origin.expect("asked").unwrap_err();
        assert!(origin.contains(want), "{remote}: {origin}");
        assert!(!origin.contains(not), "{remote}: {origin}");
    }

    // A git that never answers about the remote: the subject is the deadline. It must expire
    // only once the fake is at the remote command (the commands before it have to answer, or
    // the call fails for another reason), which no fixed short deadline can promise (it was
    // 700 ms, AUS-48); the fake blocks on a fifo nobody writes, and is killed by the deadline.
    //
    // A product that ignored that deadline would wait on the fifo forever, so the call has a
    // bound of the test's own: `deadline + PATIENT` (the deadline is never above `PATIENT`, so
    // an honoured one always ends the call first, however loaded the machine). Past it the
    // future is dropped, which kills the fake with its process group, and the test says why
    // (PR #46 review, B1).
    let origin = grown(Duration::from_millis(700), async |deadline| {
        let dir = tempdir();
        let hold = t.fifo(dir.path(), "hold");
        let program = fake_git(
            &t,
            dir.path(),
            &format!("printf '{SHA}\\n'"),
            "printf '## main\\0'",
            &format!(
                "touch '@dir@/at-remote'; read _ < '{}'; exit 0",
                hold.display()
            ),
        );
        let mut params = git_params(&program);
        params.timeout = deadline;
        let bound = deadline + PATIENT;
        let head = tokio::time::timeout(
            bound,
            forge::head(
                &params,
                &local(dir.path()),
                true,
                None,
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the origin command was not cut off at its deadline of {deadline:?}: still \
                 waiting after {bound:?}"
            )
        });
        // Cut off before the remote command: not what is being asked.
        if !dir.path().join("at-remote").exists() {
            return None;
        }
        Some(head.unwrap().unwrap().origin.expect("asked").unwrap_err())
    })
    .await;
    assert!(
        origin.contains("could not read the origin remote"),
        "a git that timed out: {origin}"
    );
    assert!(
        !origin.contains("no origin remote"),
        "a git that timed out: {origin}"
    );
}

/// Hardening round, N1: git's own text in a reason is bounded, sanitised and kept from holding
/// the token, for the remote and for the commands before it.
#[tokio::test]
async fn git_text_in_a_reason_is_bounded_sanitised_and_guarded() {
    let Some(t) = tools(&["cat"]) else { return };
    let run = |rev_parse: String, remote: String| {
        let t = &t;
        async move {
            let dir = tempdir();
            let program = fake_git(t, dir.path(), &rev_parse, "printf '## main\\0'", &remote);
            let secret = token();
            forge::head(
                &git_params(&program),
                &local(dir.path()),
                true,
                Some(&secret),
                &CancellationToken::new(),
            )
            .await
            .unwrap()
        }
    };
    let ok_rev = format!("printf '{SHA}\\n'");

    // The remote's stderr holds the token.
    let head = run(
        ok_rev.clone(),
        format!("echo 'fatal: bad url for {TOKEN} in config' >&2; exit 128"),
    )
    .await
    .unwrap();
    let origin = head.origin.unwrap().unwrap_err();
    assert!(
        origin.contains("could not read the origin remote"),
        "{origin}"
    );
    assert!(!origin.contains(TOKEN), "{origin}");

    // An upper-case copy too.
    let head = run(
        ok_rev.clone(),
        format!("echo 'fatal: {}' >&2; exit 128", TOKEN.to_ascii_uppercase()),
    )
    .await
    .unwrap();
    assert!(
        !head
            .origin
            .unwrap()
            .unwrap_err()
            .to_ascii_lowercase()
            .contains(TOKEN)
    );

    // A very long line with escape sequences: bounded and clean.
    let head = run(
        ok_rev.clone(),
        "printf '\\033[31m%05000d\\033]0;title\\007\\n' 0 >&2; exit 128".to_owned(),
    )
    .await
    .unwrap();
    let origin = head.origin.unwrap().unwrap_err();
    assert!(
        origin.chars().count() <= 400,
        "{} characters",
        origin.chars().count()
    );
    assert!(!origin.chars().any(char::is_control), "{origin:?}");
    assert!(
        origin.contains("could not read the origin remote"),
        "{origin}"
    );

    // The commands before it: a failing rev-parse whose stderr holds the token.
    let why = run(
        format!("echo 'fatal: {TOKEN}' >&2; exit 128"),
        "exit 2".to_owned(),
    )
    .await
    .unwrap_err();
    // Replaced whole: what git said held the token.
    assert!(why.contains("not shown"), "{why}");
    assert!(!why.contains(TOKEN), "{why}");
    // And a rev-parse failure that does not hold it keeps git's words.
    let plain = run(
        "echo 'fatal: not a git repository' >&2; exit 128".to_owned(),
        "exit 2".to_owned(),
    )
    .await
    .unwrap_err();
    assert!(
        plain.contains("git rev-parse") && plain.contains("not a git repository"),
        "{plain}"
    );
}

/// Hardening round, N1: `git status`, the second command, gets the same guard as the others.
#[tokio::test]
async fn git_status_text_in_a_reason_is_guarded() {
    let Some(t) = tools(&["cat"]) else { return };
    let run_status = |status: String| {
        let t = &t;
        async move {
            let dir = tempdir();
            let program = fake_git(
                t,
                dir.path(),
                &format!("printf '{SHA}\\n'"),
                &status,
                "exit 2",
            );
            let secret = token();
            forge::head(
                &git_params(&program),
                &local(dir.path()),
                true,
                Some(&secret),
                &CancellationToken::new(),
            )
            .await
            .unwrap()
        }
    };
    let why = run_status(format!("echo 'fatal: {TOKEN}' >&2; exit 128"))
        .await
        .unwrap_err();
    assert!(why.contains("not shown"), "{why}");
    assert!(!why.contains(TOKEN), "{why}");
    let plain = run_status("echo 'fatal: not a git repository' >&2; exit 128".to_owned())
        .await
        .unwrap_err();
    assert!(plain.contains("not a git repository"), "{plain}");
}

#[tokio::test]
async fn head_failures_are_reasons() {
    let Some(t) = tools(&["cat"]) else { return };
    // No commit yet: `rev-parse --verify --quiet` exits 1 and prints nothing.
    let dir = tempdir();
    let program = fake_git(
        &t,
        dir.path(),
        "exit 1",
        "printf '## No commits yet on main\\0'",
        "exit 2",
    );
    let why = forge::head(
        &git_params(&program),
        &local(dir.path()),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.contains("git rev-parse"), "{why}");
    // Not a commit id.
    let dir = tempdir();
    let program = fake_git(
        &t,
        dir.path(),
        "printf 'HEAD\\n'",
        "printf '## main\\0'",
        "exit 2",
    );
    let why = forge::head(
        &git_params(&program),
        &local(dir.path()),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.contains("no commit yet"), "{why}");
    // `git status` fails: the state of the checkout is not known, so neither is "not pushed".
    let dir = tempdir();
    let program = fake_git(
        &t,
        dir.path(),
        &format!("printf '{SHA}\\n'"),
        "echo 'fatal: not a git repository' >&2; exit 128",
        "exit 2",
    );
    let why = forge::head(
        &git_params(&program),
        &local(dir.path()),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.contains("not a git repository"), "{why}");
    // A remote fleet has no checkout.
    let remote = FlakeRef::new("github:example/fleet").unwrap();
    let why = forge::head(
        &git_params(&program),
        &remote,
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(why.contains("not a local directory"), "{why}");
}

fn real_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=auspex", "-c", "user.email=auspex@invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test]
async fn head_of_a_real_repository() {
    if find_on_path("git").is_none() {
        assert!(!in_nix_build(), "git is not on PATH inside the Nix build");
        eprintln!("SKIPPED: git is not on PATH");
        return;
    }
    let dir = tempdir();
    let repo = dir.path().join("fleet");
    fs::create_dir(&repo).unwrap();
    real_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("flake.nix"), "{}\n").unwrap();
    real_git(&repo, &["add", "flake.nix"]);
    real_git(&repo, &["commit", "-q", "-m", "one"]);
    real_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@forge.example.org:owner/fleet.git",
        ],
    );
    let want = real_git(&repo, &["rev-parse", "HEAD"]);
    let program = find_on_path("git").unwrap();
    let head = forge::head(
        &git_params(&program),
        &local(&repo),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(head.commit, want);
    assert_eq!(head.upstream, Upstream::None);
    assert_eq!(
        head.origin,
        Some(Ok(Remote {
            host: "forge.example.org".to_owned(),
            repo: "owner/fleet".to_owned()
        }))
    );
    // `HEAD` is the commit, not the working tree: a dirty file does not change it.
    fs::write(repo.join("flake.nix"), "{ dirty = true; }\n").unwrap();
    let again = forge::head(
        &git_params(&program),
        &local(&repo),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(again.commit, want);
}

/// Fix round 1, finding 5: the exit status that means "no such remote" is a fact about git, so it
/// is pinned against the real one.
#[tokio::test]
async fn a_real_repository_without_an_origin_says_so() {
    let Some(program) = find_on_path("git") else {
        assert!(!in_nix_build(), "git is not on PATH inside the Nix build");
        eprintln!("SKIPPED: git is not on PATH");
        return;
    };
    let dir = tempdir();
    let repo = dir.path().join("fleet");
    fs::create_dir(&repo).unwrap();
    real_git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("flake.nix"), "{}\n").unwrap();
    real_git(&repo, &["add", "flake.nix"]);
    real_git(&repo, &["commit", "-q", "-m", "one"]);
    let head = forge::head(
        &git_params(&program),
        &local(&repo),
        true,
        None,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    let origin = head.origin.expect("asked").unwrap_err();
    assert_eq!(origin, "the fleet repository has no origin remote");
}
