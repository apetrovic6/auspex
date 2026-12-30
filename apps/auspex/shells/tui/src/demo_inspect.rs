//! The demo's configuration tree: a few options, one that throws, one that is kept back and a
//! long list. No process is run.

use std::time::Duration;

use auspex_domain::inspect::compare::Compared;
use auspex_domain::inspect::files::{FileList, FileRows, Found, Marked, Module, RowFound, What};
use auspex_domain::inspect::origin::{Declaration, Definition, Meta, Origin};
use auspex_domain::inspect::{
    Answer, HIDDEN_ERROR, Loaded, NAMES_SHOWN, Segment, Value, secret_path,
};
use auspex_effects::inspect::Job;
use auspex_effects::{CancellationToken, Cancelled};
use tokio::sync::mpsc::UnboundedReceiver;

/// How long the demo takes to load its "flake", and to look at a node.
const LOAD: Duration = Duration::from_millis(600);
const LOOK: Duration = Duration::from_millis(5);

/// How many packages the demo's long list has.
const PACKAGES: usize = 1200;

fn set(names: &[&str]) -> Value {
    Value::Set {
        total: names.len(),
        names: names
            .iter()
            .take(NAMES_SHOWN)
            .map(|n| (*n).to_owned())
            .collect(),
    }
}

fn string(s: &str) -> Value {
    Value::Str {
        bytes: s.len(),
        text: s.to_owned(),
    }
}

fn boolean(b: bool) -> Value {
    Value::Scalar(b.to_string())
}

fn node(machine: &str, path: &[Segment], reveal: bool) -> Result<Value, String> {
    let names: Vec<&str> = path
        .iter()
        .map(|s| match s {
            Segment::Attr(a) => a.as_str(),
            Segment::Index(_) => "#",
        })
        .collect();
    Ok(match names.as_slice() {
        [] => set(&["environment", "networking", "services", "system", "users"]),
        ["environment"] => set(&["systemPackages"]),
        ["environment", "systemPackages"] => Value::List { total: PACKAGES },
        ["environment", "systemPackages", "#"] => {
            let i = match path.last() {
                Some(Segment::Index(i)) => *i,
                _ => 0,
            };
            Value::Derivation(format!("demo-package-{i}"))
        }
        ["networking"] => set(&["domain", "firewall", "hostName"]),
        ["networking", "domain"] => Value::Scalar("null".to_owned()),
        ["networking", "firewall"] => set(&["allowedTCPPorts", "enable"]),
        ["networking", "firewall", "allowedTCPPorts"] => Value::List { total: 2 },
        ["networking", "firewall", "allowedTCPPorts", "#"] => Value::Scalar(
            match path.last() {
                Some(Segment::Index(0)) => "22",
                _ => "443",
            }
            .to_owned(),
        ),
        ["networking", "firewall", "enable"] | ["services", "openssh", "enable"] => boolean(true),
        ["networking", "hostName"] => string(machine),
        ["services"] => set(&["nginx", "openssh"]),
        ["services", "nginx"] => set(&["enable", "virtualHosts"]),
        ["services", "nginx", "enable"] => boolean(false),
        ["services", "nginx", "virtualHosts"] => {
            return Err(
                "error: The option `services.nginx.virtualHosts' was accessed but has no value \
                 defined."
                    .to_owned(),
            );
        }
        ["services", "openssh"] => set(&["banner", "enable"]),
        ["services", "openssh", "banner"] => string("Authorised use only.\nAll is logged."),
        ["system"] => set(&["build", "stateVersion"]),
        ["system", "build"] => set(&["toplevel"]),
        ["system", "build", "toplevel"] => {
            Value::Derivation(format!("nixos-system-{machine}-26.05"))
        }
        ["system", "stateVersion"] => string("26.05"),
        ["users"] => set(&["users"]),
        ["users", "users"] => set(&["root"]),
        ["users", "users", "root"] => set(&["hashedPassword", "shell"]),
        ["users", "users", "root", "hashedPassword"] if reveal => string("$y$demo$not-a-real-hash"),
        ["users", "users", "root", "hashedPassword"] => Value::Withheld,
        ["users", "users", "root", "shell"] => {
            Value::Path("/run/current-system/sw/bin/bash".to_owned())
        }
        _ => return Err("error: attribute missing".to_owned()),
    })
}

/// Where the demo's values were "set": `hostName` has an overridden definition, `virtualHosts`
/// has a value that throws, and a password's definitions are kept back.
fn origin(machine: &str, path: &[Segment], reveal: bool) -> Origin {
    let names: Vec<String> = path
        .iter()
        .filter_map(|s| match s {
            Segment::Attr(a) => Some(a.clone()),
            Segment::Index(_) => None,
        })
        .collect();
    let root = "/nix/store/00000000000000000000000000000000-source";
    let module = |name: &str| format!("{root}/modules/{name}.nix");
    let mine = format!("{root}/machines/{machine}/configuration.nix");
    let throws = names.last().is_some_and(|n| n == "virtualHosts");
    let password = names.last().is_some_and(|n| n == "hashedPassword");
    let (type_name, default, winner, loser) = if password {
        (
            "null or string",
            "null",
            "\"$y$demo$not-a-real-hash\"",
            "\"$y$demo$an-older-one\"",
        )
    } else if names.last().is_some_and(|n| n == "hostName") {
        ("string", "\"nixos\"", "", "\"nixos-base\"")
    } else {
        (
            "value",
            "{ 0 attributes }",
            "{ 1 attributes }",
            "{ 0 attributes }",
        )
    };
    let winner = if winner.is_empty() {
        format!("\"{machine}\"")
    } else {
        winner.to_owned()
    };
    let hidden = !reveal && secret_path(path);
    let value_of =
        |value: String| {
            if throws {
                Err("error: The option `services.nginx.virtualHosts' was accessed but has no value \
                 defined."
                .to_owned())
            } else {
                Ok(vec![value])
            }
        };
    let mut found = Origin {
        meta: Some(Ok((!names.is_empty()).then(|| Meta {
            used: path.len(),
            loc: names.clone(),
            submodule: names.first().is_some_and(|n| n == "users"),
            type_name: Some(type_name.to_owned()),
            has_default: true,
            has_default_text: false,
            has_apply: false,
            declarations: vec![Declaration {
                file: module("options"),
                line: Some(12),
            }],
        }))),
        state: Some(Ok((100, true))),
        winners: Some(Ok(vec![mine.clone()])),
        winner_values: Some(value_of(winner)),
        default: Some(Ok(default.to_owned())),
        description: Some(Ok("What the demo says this option is for.".to_owned())),
        all: Some(Ok(vec![
            Definition {
                file: module("base"),
                priority: 1000,
            },
            Definition {
                file: mine,
                priority: 100,
            },
        ])),
        loser_values: Some(Ok(vec![loser.to_owned()])),
        roots: vec![(String::new(), root.to_owned())],
        hidden: false,
        ..Origin::default()
    };
    if hidden {
        found.withhold(HIDDEN_ERROR);
    }
    found
}

/// Where the demo's flake is.
const ROOT: &str = "/nix/store/00000000000000000000000000000000-source";
const NIXPKGS: &str = "/nix/store/11111111111111111111111111111111-source";

fn roots() -> Vec<(String, String)> {
    vec![
        (String::new(), ROOT.to_owned()),
        ("nixpkgs".to_owned(), NIXPKGS.to_owned()),
    ]
}

/// The demo's modules: the machine's own file, one that is partly overridden by it, one that only
/// declares, and two of nixpkgs'.
fn files(machine: &str) -> FileList {
    let module = |file: String, declares| Module {
        file,
        inline: false,
        declares,
    };
    FileList {
        modules: vec![
            module(
                format!("{ROOT}/machines/{machine}/configuration.nix"),
                false,
            ),
            module(format!("{ROOT}/modules/base.nix"), false),
            module(format!("{ROOT}/modules/options.nix"), true),
            module(
                format!("{NIXPKGS}/nixos/modules/system/boot/kernel.nix"),
                true,
            ),
            module(
                format!("{NIXPKGS}/nixos/modules/services/networking/ssh/sshd.nix"),
                true,
            ),
        ],
        nixpkgs: format!("{NIXPKGS}/nixos/modules"),
        darwin: false,
        roots: roots(),
    }
}

/// What each of the demo's files sets.
fn file_rows(file: &str) -> FileRows {
    let paths: &[&str] = if file.ends_with("/configuration.nix") {
        &[
            "networking.hostName",
            "services.openssh.enable",
            "system.stateVersion",
            "users.users",
        ]
    } else if file.ends_with("/base.nix") {
        &[
            "networking.firewall.allowedTCPPorts",
            "networking.firewall.enable",
            "networking.hostName",
        ]
    } else {
        &[]
    };
    FileRows {
        modules: 1,
        inline: 0,
        declares: paths.is_empty(),
        rows: paths
            .iter()
            .map(|p| RowFound {
                path: p.split('.').map(str::to_owned).collect(),
                found: Found::Option,
            })
            .collect(),
        roots: roots(),
    }
}

/// Whether a demo file's definition counts: `base.nix` loses the host name to the machine's own.
fn mark(file: &str, path: &[Segment]) -> Marked {
    let is = |name: &str| matches!(path.last(), Some(Segment::Attr(a)) if a == name);
    let lost = file.ends_with("/base.nix") && is("hostName");
    let priority = if lost { 1000 } else { 100 };
    let names = if is("users") {
        vec!["root".to_owned()]
    } else {
        Vec::new()
    };
    Marked {
        alias: None,
        high: Some(100),
        defs: vec![(file.to_owned(), priority)],
        won: if lost {
            Vec::new()
        } else {
            vec![file.to_owned()]
        },
        hidden: false,
        named: names.len(),
        names,
    }
}

/// What a demo machine has at a path, for `c`: most have what the first has, `luna` another
/// value, `io` has no such option and `mars` cannot be evaluated. A deployed side (`D`) has
/// booleans that were off.
fn compared(
    machine: &str,
    path: &[Segment],
    reveal: bool,
    deployed: bool,
) -> Result<Compared, String> {
    match machine {
        "io" => return Ok(Compared::NoOption),
        "mars" => return Err("error: the demo's machine cannot be evaluated".to_owned()),
        _ => {}
    }
    let secret = secret_path(path);
    if secret && !reveal {
        return Ok(Compared::Hidden);
    }
    // The first machine's tree, so that only the host name differs by itself.
    let owner = if matches!(path.last(), Some(Segment::Attr(a)) if a == "hostName") {
        machine
    } else {
        "alfrost"
    };
    let text = match node(owner, path, reveal)? {
        Value::Set { .. } if path.len() < 3 => return Ok(Compared::Group),
        Value::Set { .. } => r#"{"s":[]}"#.to_owned(),
        Value::List { total } => {
            let items: Vec<String> = (0..total.min(8)).map(|i| i.to_string()).collect();
            format!(r#"{{"l":[{}]}}"#, items.join(","))
        }
        Value::Str { text, .. } => serde_json::Value::String(text).to_string(),
        Value::Scalar(s) if (deployed || machine == "luna") && s == "true" => "false".to_owned(),
        Value::Scalar(s) => s,
        Value::Path(p) => format!(r#"{{"p":{}}}"#, serde_json::Value::String(p)),
        Value::Derivation(name) => {
            format!(r#"{{"d":"/nix/store/00000000000000000000000000000000-{name}"}}"#)
        }
        _ => return Err("error: it is a function".to_owned()),
    };
    Ok(Compared::Value {
        text,
        rootless: None,
        secret,
    })
}

async fn after(wait: Duration, cancel: &CancellationToken) -> Result<(), Cancelled> {
    tokio::select! {
        () = tokio::time::sleep(wait) => Ok(()),
        () = cancel.cancelled() => Err(Cancelled),
    }
}

pub async fn session(mut jobs: UnboundedReceiver<Job>, cancel: CancellationToken) {
    let mut loaded = false;
    loop {
        let job = tokio::select! {
            () = cancel.cancelled() => return,
            job = jobs.recv() => match job {
                Some(job) => job,
                None => return,
            },
        };
        let wait = if loaded { LOOK } else { LOAD };
        let answer = after(wait, &job.cancel).await.map(|()| Answer {
            source: Some("rev 9f3c2a1 + uncommitted changes".to_owned()),
            node: match &job.what {
                What::Node => node(&job.machine, &job.path, job.reveal),
                What::Origin => Ok(Value::Origin(Box::new(origin(
                    &job.machine,
                    &job.path,
                    job.reveal,
                )))),
                What::Files => Ok(Value::Files(Box::new(files(&job.machine)))),
                What::FileRows(file) => Ok(Value::FileRows(Box::new(file_rows(file)))),
                What::FileRow(file) => Ok(Value::Marked(Box::new(mark(file, &job.path)))),
                // The deployed side of `D` is told apart by the other demo values.
                What::Compare => compared(&job.machine, &job.path, job.reveal, job.at.is_some())
                    .map(|c| Value::Compared(Box::new(c))),
                What::Source => Ok(Value::Compared(Box::new(Compared::Looked))),
            },
            loaded: matches!(job.what, What::Compare | What::Source).then(|| Loaded {
                repl: 1,
                fingerprint: Some("demo".to_owned()),
            }),
        });
        loaded |= answer.is_ok();
        let _ = job.reply.send(answer);
    }
}
