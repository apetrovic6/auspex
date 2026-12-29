//! The demo's configuration tree: a few options, one that throws, one that is kept back and a
//! long list. No process is run.

use std::time::Duration;

use auspex_domain::inspect::{Answer, NAMES_SHOWN, Segment, Value};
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
            node: node(&job.machine, &job.path, job.reveal),
            loaded: None,
        });
        loaded |= answer.is_ok();
        let _ = job.reply.send(answer);
    }
}
