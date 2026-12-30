//! `Effect::Inspect`: one evaluator task per inspector session, fed the core's requests.
//!
//! The task is on the shell's tracker under its root token, so quit and a signal wait for the
//! `nix repl` to be killed and reaped like every other child. Nothing here writes to any log: an
//! answer holds configuration values.

use std::sync::Arc;

use auspex_core::effects::{InspectAnswer, InspectOp, InspectRequest};
use auspex_domain::behind::DeployedCommit;
use auspex_domain::fleet::MachineClass;
use auspex_domain::inspect::Path;
use auspex_domain::inspect::files::What;
use auspex_effects::Cancelled;
use auspex_effects::inspect::Job;
use crux_core::Request;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::oneshot;

use super::{Shell, lock};

impl Shell {
    pub(super) fn inspect(self: &Arc<Self>, request: Request<InspectRequest>) {
        let op = request.operation.clone();
        let (flake, machine, class, path, reveal, what) = match op.op {
            InspectOp::Eval {
                flake,
                machine,
                class,
                path,
                reveal,
            } => (flake, machine, class, path, reveal, What::Node),
            InspectOp::Origin {
                flake,
                machine,
                class,
                path,
                reveal,
            } => (flake, machine, class, path, reveal, What::Origin),
            InspectOp::Files {
                flake,
                machine,
                class,
                what,
                path,
                reveal,
            } => (flake, machine, class, path, reveal, what),
            InspectOp::Compare {
                flake,
                machine,
                class,
                path,
                reveal,
                at,
                look,
            } => {
                let what = if look { What::Source } else { What::Compare };
                self.compare(request, (flake, machine, class, path, reveal), what, at);
                return;
            }
            InspectOp::Close => {
                // Dropping the sender ends the task, which kills the repl.
                lock(&self.inspector).take_if(|(s, _)| *s == op.session);
                return;
            }
        };
        let jobs = {
            let mut held = lock(&self.inspector);
            match held.as_ref() {
                Some((session, jobs)) if *session == op.session => jobs.clone(),
                _ => {
                    let (jobs, incoming) = unbounded_channel();
                    let shell = Arc::clone(self);
                    let token = self.root.child_token();
                    self.tasks.spawn(async move {
                        shell.backend.inspect_session(incoming, token).await;
                    });
                    *held = Some((op.session, jobs.clone()));
                    jobs
                }
            }
        };
        let cancel = self.open(op.id);
        let (reply, answer) = oneshot::channel();
        // A task that has gone shows below, as a reply that never comes.
        let _ = jobs.send(Job {
            flake,
            machine,
            class,
            path,
            reveal,
            what,
            at: None,
            cancel: cancel.clone(),
            reply,
        });
        self.one_shot(op.id, request, async move {
            match answer.await {
                Ok(answer) => answer,
                Err(_) if cancel.is_cancelled() => Err(Cancelled),
                Err(_) => Ok(InspectAnswer::failed("the evaluator stopped")),
            }
        });
    }

    /// One machine's side of a comparison: an evaluator for this question alone. The answer is
    /// handed on once its `nix repl` is gone, so a run holds one at a time.
    fn compare(
        self: &Arc<Self>,
        request: Request<InspectRequest>,
        (flake, machine, class, path, reveal): (String, String, MachineClass, Path, bool),
        what: What,
        at: Option<DeployedCommit>,
    ) {
        let id = request.operation.id;
        let (jobs, incoming) = unbounded_channel();
        let shell = Arc::clone(self);
        let token = self.root.child_token();
        let session = self.tasks.spawn(async move {
            shell.backend.inspect_session(incoming, token).await;
        });
        let cancel = self.open(id);
        let (reply, answer) = oneshot::channel();
        let _ = jobs.send(Job {
            flake,
            machine,
            class,
            path,
            reveal,
            what,
            at,
            cancel: cancel.clone(),
            reply,
        });
        drop(jobs);
        self.one_shot(id, request, async move {
            let answer = answer.await;
            // A panicked evaluator task has been reported where it panicked.
            let _ = session.await;
            match answer {
                Ok(answer) => answer,
                Err(_) if cancel.is_cancelled() => Err(Cancelled),
                Err(_) => Ok(InspectAnswer::failed("the evaluator stopped")),
            }
        });
    }
}
