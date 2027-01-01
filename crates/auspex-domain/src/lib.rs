//! auspex's pure rules: everything about a Clan fleet that can be decided without touching
//! the world.
//!
//! **Admission rule.** A function belongs here when it takes values and returns values: no
//! I/O, no async, no process spawning, no filesystem, no clock, no environment. Anything that
//! *obtains* an input (running ssh, reading `flake.lock`, asking Prometheus, resolving a
//! hostname, reading the time) is an effect and lives in `auspex-effects`; anything that
//! *sequences* effects lives in the Crux core. If a rule here needs "now", it takes the age
//! as an argument.
//!
//! The reason for the rule is that every parser and status rule here fails quietly when it is
//! wrong — a probe that reads `/run/current-system` as installed when it is missing, a target
//! that passes `-oProxyCommand=…` to ssh — and pure functions are the only kind that can be
//! tested exhaustively against fixtures.
//!
//! Modules, one per concern:
//!
//! - [`access`]: the option diff between deployed and pending, and its lockout rules.
//! - [`act`]: how an action ended: its short summary and the plain words for an ssh failure.
//! - [`alerts`]: firing Alertmanager alerts and which machine each is about.
//! - [`behind`]: how many commits a deployed revision is behind the fleet repository's `HEAD`.
//! - [`ci`]: the CI badge for the fleet's current commit: the forge's combined status, the
//!   `origin` remote's repository, and when not to ask.
//! - [`notify`]: what is worth telling someone who is not looking, and in which words.
//! - [`inputs`]: the direct inputs of a flake and how old each is, from `flake.lock`.
//! - [`inspect`]: the config inspector's tree: what to evaluate next, what to show, what to keep back.
//! - [`journal`]: a failed unit's name, the script that reads its journal, and what it printed.
//! - [`journals`]: one unit's journal across the fleet: the command's words and the merge.
//! - [`files`]: how many of the commits a machine is behind touch a file it imports.
//! - [`fleet`]: machines, the inventory parser, ssh targets, their resolution and the
//!   ssh argument vector, and the homelab-safety lints.
//! - [`observe`]: the probe scripts, their parser, and merging Prometheus samples.
//! - [`preflight`]: the checks before an update (fleet tree, free disk, duplicate address) and
//!   the rule for typed confirmation.
//! - [`listing`]: which machines the list shows: the tag filter and grouping
//! - [`roll`]: updating many machines (`U`): rolling groups by tag, Kubernetes node state, and
//!   what "healthy again" means.
//! - [`runners`]: the CI runners view: scopes, joining a runner to its machine and unit, the badges,
//!   and the status line.
//! - [`eval`]: `nix-eval-jobs` lines, the eval cache key and the cache entry.
//! - [`closure`]: the two closure queries' script and output parser.
//! - [`diff`]: bounded package previews from two runtime closures.
//! - [`status`]: the status-badge rules.
//! - [`report`]: the versioned `--json` contract.
//! - [`text`]: making remote-controlled text safe for a terminal, for adapters too.
//! - [`vars`]: what `clan vars check` printed and the generators nix lists, without a value.

pub mod access;
pub mod act;
pub mod alerts;
pub mod behind;
pub mod ci;
pub mod closure;
pub mod diff;
pub mod dryallow;
pub mod eval;
pub mod files;
pub mod fleet;
pub mod history;
pub mod inputs;
pub mod inspect;
pub mod journal;
pub mod journals;
pub mod listing;
pub mod notify;
pub mod observe;
pub mod preflight;
pub mod reboot;
pub mod report;
pub mod restarts;
pub mod roll;
pub mod rollback;
pub mod runners;
pub mod status;
pub mod text;
pub mod vars;
