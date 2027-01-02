# auspex

The Crux app: one core holding the decisions, one terminal shell drawing them.

```
core/           what to ask the fleet, in what order, and what the answers mean — no I/O
shells/tui      terminal (ratatui): rendering, keys, and fulfilling the core's effects
```

The core never performs an effect; it asks for one, and the shell fulfils it by calling
`crates/auspex-effects` (ssh, nix, Prometheus, Alertmanager, the binary cache, the forge's CI status, the CI runners). The rules both sides apply
live in `crates/auspex-domain`. Dependencies point inward: the core never sees the effects
crate.

```sh
just apps/auspex/dev              # format, lint, build and test every crate here
just apps/auspex/shells/tui/run
```

## Running it

```sh
auspex                       # the TUI; starts read-only (observe mode), `A` turns act mode on
auspex --plain               # scan once, print one line per machine, exit
auspex --json                # scan once, print the fleet report (the versioned contract)
auspex --demo                # a scripted fleet: no machine, nix, cache or network is touched
auspex --flake ~/clan/fleet  # the fleet flake; else CLAN_DIR, then config `flake`, then .
```

Headless exit status: 0 for a scan that completed with no fleet-level error; 1 only when the
fleet has a problem (the machine list or the evaluator failed, or `timeouts.settle` cut the
scan short); 2 when auspex itself could not do its job (a usage or config error, no usable
terminal, the report could not be written, a closed pipe on stdout); 128 + n after signal n.
Unreachable or out-of-date machines are findings, not failures. With Prometheus configured
but unreachable, headless mode says so on stderr and takes health from ssh. With Alertmanager
configured but unreachable, it says so on stderr too, and the alerts are unknown (see Alerts).

Clan's inventory adds `all` and the machine's class (`nixos` or `darwin`) to every machine's
tags. The TUI's detail panel leaves those two out of its `tags:` list (they say nothing the
class does not); `--json` keeps the inventory's full list, and `--plain` prints no tags.

The package carries `nix-eval-jobs` (used only when none is on `PATH`), which with the nix
libraries it links adds about 170 MiB to the closure: the price of `nix run` working on a
system without it.

In the TUI, `?` lists the live keymap (`[keymap]` in the config rebinds any action; an empty
list unbinds it). A plain-path fleet inside a git repository is evaluated as a `git+file`
reference, so **a machine file that is not tracked yet is not evaluated** (the same rule as
`nix build .#…`): `git add` it.

**Filtering and grouping.** `:filter tag=k8s` shows only the machines with that tag (several
`tag=` words: all of them), `/tag=k8s` with Enter does the same, and `:filter` alone clears it.
`:group k8s-master k8s-server` lists them under those headings, each once under the first one it
has, the rest under `other`; `:group` alone ends it. A tag with a space in it cannot be named. It is display only and not kept after
quitting: `U`, `r` and the scan still cover every machine, and `--plain`, `--json` and
notifications do not change. The list's title says how many are shown and how many hidden ones
have failed units, alerts or no answer. No key acts on a hidden machine; a question already open
keeps its machine.

## Acting on a machine

auspex starts in **observe** mode, always: act mode is never persisted, and `--plain` and `--json` can
never leave it. `A` asks `turn on act mode? y/N`; the status bar then shows `ACT` in a warning
colour, and `A` turns it off again at once. In observe mode `u`, `s`, `X` and `B` only say `act mode is off (A)`.

| Key | What it does |
|---|---|
| `u` | Act mode only. Runs the checks below, then asks `update luna to 0a1b2c3d nixos-system-luna-…? y/N` (the pending system as the detail panel shows it, hash prefix first; the machine's name typed, for a public one), then runs exactly `clan machines update --host-key-check strict --flake <fleet> -- luna` with the fleet's pinned `clan` (found from its lock, never from `PATH`). One machine, named, validated against the inventory; one action at a time. Tab in the question asks what the update would restart (see below). |
| `U` | Act mode only. Updates **every machine with an update pending**, rolling per tag (see *Updating everything* below): one question for the whole plan (the order, how many at once, what is skipped and why), then each machine goes through the checks of `u` at its turn. Frozen machines are skipped, and while it is unknown which are frozen `U` refuses outright, as `u` does. TUI only: `--plain` and `--json` never have it. |
| `:update tag=<t>… [parallel=<n>]` | Act mode only. `U` over the pending machines that have every one of the tags (see *Updating one tag* below). |
| `b` | Builds the machine's pending system here (`nix build --no-link --print-out-paths --no-write-lock-file <fleet>#nixosConfigurations.luna.config.system.build.toplevel`; `darwinConfigurations.<m>.system` for darwin). Changes nothing on any machine, so it needs no act mode. Refused for a machine of another system than this one. |
| `s` | Act mode only. Suspends the TUI and opens `ssh` to the selected machine (see below); when ssh ends the TUI is back, and the status bar says `ssh to luna exited (code N)`. |
| `X` | Act mode only. Reboots the machine, after its name is typed (see *Rebooting a machine* below). |
| `B` | Act mode only. Rolls the machine back to the generation chosen in `H`, or the one an offer names, after its name is typed (see *Rolling back* below). |
| `f` | Freezes the machine: `u` refuses it from then on (`luna is frozen; f to unfreeze`) and a later `U` will skip it. Shows `❄` in the list and `frozen` in the detail panel. **Needs no act mode**, because it only prevents changes. On a frozen machine `f` asks `unfreeze luna? updates to it will be possible again. y/N` (answered like every question: only once it could be read). A freeze is kept across restarts, per fleet, in `$XDG_STATE_HOME/auspex/state.toml` (see *Freezing* below), and every freeze and unfreeze is a row in the action log. |
| `L` | The Log tab: the streamed output of the current and last action, standard error in its own colour, the last 10 000 lines of each, following the tail until you scroll up (`k`, `Ctrl-u`, `gg`; `G` follows again). `Tab` switches to the adapters' notes. |
| `J` | The journal of a failed unit (see *A failed unit's journal* below). Read-only, no act mode. |
| `:journal <unit> [2h]` | One unit's journal from every machine, as one stream (see *One unit's journal across machines*). Read-only. |
| `:inputs` | How old each direct input of the fleet's flake is, from `flake.lock` (see *The flake's inputs*). Read-only. |
| `H` | The machine's history (see *A machine's history* below): timeline and generations. Read-only, no act mode. |
| `v` | The Vars tab (see *Clan vars* below): each vars generator of the selected machine and its status. Read-only; `r` asks again, `q` or `Esc` closes it. Remappable as `vars`. |
| `i` | The machine's evaluated configuration as a tree (see *The config inspector* below). Read-only, no act mode. |
| `R` | The Runners tab (see *CI runners* below): every runner the configured forges list, with its machine's unit, memory against its cap and badges, and what each forge's queue holds. Read-only; `q` or `Esc` closes it. |

**`s` is your own ssh, not auspex's.** It runs `ssh -o ControlMaster=no -o ControlPath=<runtime dir>/auspex/%C [-p port] -- user@host` for the machine's target (the same user, host and port the probes use), with the terminal. auspex's own `-o` options come first, so your `ControlPath` and `ControlMaster` never apply, with a live master or without one. Your agent, your `SSH_ASKPASS` and your prompts (host keys, passwords, passphrases) work, because none of auspex's probe guards (`BatchMode`, no tty, askpass removed) apply to it. **Which connection it uses depends on whether auspex holds a live control master for that host.** If it does, the session is a channel on *that* connection: no second agent approval, but the connection is auspex's, so its settings decide the transport, not your `~/.ssh/config`: a keepalive of 5 s (a network drop of about 15 s ends the session: 5 s times `ServerAliveCountMax`, which is 3 unless the machine's options set it, 1 to 5, so 5 to 25 s; a direct ssh under your own keepalive settings might have survived it), and its `Compression`, `TCPKeepAlive` and `IPQoS`. What is per session still follows your config (`ForwardAgent`, `RemoteCommand`, `SendEnv`, the tty). If there is no live master, ssh connects directly under your `~/.ssh/config` entirely, and leaves no master behind (a socket left by a dead master makes ssh print `Control socket connect(...): Connection refused` first). While ssh runs auspex draws nothing and reads no key (its probes and an update's output carry on, and the Log tab has them when you are back), and Ctrl-C, Ctrl-\ and Ctrl-Z go to ssh: Ctrl-Z does not suspend it (auspex has no job control to bring it back, so a stopped ssh is continued at once). Signals: ssh is in auspex's process group, so the terminal's own signals reach auspex as well as ssh and auspex ignores them: that includes a `kill -INT` or `kill -QUIT` aimed at auspex from another terminal while ssh runs (SIGTERM and SIGHUP are obeyed, below). After ssh ends auspex waits 100 ms for a late copy of such a signal and discards it, which is a timing heuristic: on a very loaded machine one that is noticed later still quits auspex. The SIGTSTP handler, installed the first time you press `s`, stays for the rest of the run, so a `kill -TSTP` aimed at auspex itself no longer stops it. ssh may leave your terminal in raw mode (it cannot restore it when it is killed): auspex saves the terminal's modes before ssh and puts them back as soon as it ends, on every path. A panic in auspex while ssh runs writes only its message, as plain text with no escape sequences, to the terminal ssh is using; it does not touch the terminal's modes or screen. **To get back, leave ssh the way you would anywhere: `exit`, Ctrl-D, or `~.` on a new line.** Whatever its exit code, or if it was killed, the TUI redraws and says how it ended; keys typed to a dead ssh are discarded. If auspex is sent `SIGTERM` or `SIGHUP` while ssh runs, it ends ssh (`SIGTERM`, then `SIGKILL` after 3 s), leaves your terminal as it is (normal screen, cursor shown) and exits with 128 plus the signal. `s` is refused with a reason in observe mode ("act mode is off (A)"), for a machine whose target did not parse, and in `--demo` (nothing real to ssh to); `--plain` and `--json` never have it.

**Questions are answered only once they could be read.** A `y/N` question is not answered by a key that arrives before it has been on screen, whole, for 0.3 s (typeahead such as `Ayuy` in one burst, or a `y` typed by habit right behind the `u`, is discarded and the question stays open). A pane too small to show the whole question shows "terminal too small to ask" instead, and nothing answers it until the pane is large enough and the 0.3 s have passed. A paste is never a `y`: bracketed paste is on, so pasted text is not typed, and with a readable question open it answers no. A second `Ctrl-C` that arrives within that 0.3 s of the quit question is ignored for the same reason.

**`clan` deploys the working tree as it is at `y`**, not the evaluation auspex showed in the question, which may be hours old (auspex left open, the tree edited, `git pull`). auspex compares the pending system with the one it asked about: if a refresh changed it, `y` asks again about the new one and deploys nothing. Edits to the tree since the last evaluation are not seen by that check.

### Before an update: the checks and the confirmation

`u` does not ask at once. It first looks at what the update is about to do, and then shows
**one dialog** with everything it found: what **refuses** the update first (there is no way to
proceed; any key closes the dialog), then the **warnings**, then the question. While it looks
(the tree look, one git status, `HEAD` and a fingerprint of the changes, and a size query, each at most `timeouts.diff`) the dialog says so, and any key
cancels the look.

| Check | Refuses | Warns |
|---|---|---|
| **The fleet repository** (`git status` in the fleet directory, read-only: no hooks, no filters, no index rewrite) | never | uncommitted changes to tracked files (untracked files do not count: nix ignores them); `HEAD` ahead of its upstream; no upstream (or a deleted one, or a detached `HEAD`); the check could not run; the uncommitted changes could not be fingerprinted (see "What 'the same uncommitted changes' means") |
| **Free disk on the target's `/nix/store`** (the probe's `df -Pk /nix/store`, not `/`: with impermanence `/` is a tmpfs) | free is less than what the update adds plus 1 GiB. What it adds is the NAR size of the pending closure's paths that are **not** in the machine's own closure (the package preview fetches that one), or, when the machine's closure is not known, the whole pending closure; the dialog says which was counted. Sizes come from `nix path-info --recursive --size`, against the local store first and then the binary cache. **Refused too while the machine's probe is still out** (a refresh clears the probes): "not here yet" is not "not known" | the free space or the closure's size is not known (the probe answered without the field, or the size could not be had) |
| **Duplicate address** (the shared-IP lint) | the machine's target resolves to an address another machine's does too (the dialog names which), **or its address is not known** (the rule fails closed: a hostname that did not resolve cannot be told apart from another machine), **or address resolution is still out** (after a refresh, until it answers no collision can be ruled out) | other machines' addresses are not known because their resolution finished and failed |

A check that fails to *run* is a warning, not a refusal, except the duplicate-address rule.
The free space is the probe's, from the last scan. The estimate is still an overestimate (the
store holds older generations, and paths are shared between them), which is the safe direction.
`u` itself is refused ("still probing luna", "still resolving addresses") while either is out, and
the same rules decide again at `y`: a typed name that became required, or a warning that was not in
the dialog, asks again instead of deploying.

**The fleet tree at the `y`** is read once more, under the update lock, and the update starts only
on the same `HEAD` commit and the same uncommitted changes the dialog was answered about; otherwise
nothing is deployed and the notice names both commits (or says the uncommitted changes changed).

**What "the same uncommitted changes" means.** For a tree with changes to tracked files, auspex
hashes (SHA-256) what nix would evaluate: auspex evaluates the fleet as a `git+file` flake, which
reads the tracked files as they are in the **worktree**, so the digest covers each tracked
file's bytes and executable bit (a symlink's target) and which paths are tracked (the index's
paths, stages and assume-unchanged tags), and not the index's blob ids: `git add` of a file that
is already edited, a stash popped back, or the staging of a deletion (`git add -A`, `git add -u`, `git rm`: a tracked file that is missing is absent for nix either way) changes nothing nix reads and is not a change; a
further edit is, staged or not. It is bounded to 1 GiB read and 30 s, as the evaluation cache
key is, and the whole tree look (the status, `HEAD`, and this) to `timeouts.diff`. Untracked
files, ignored or not, are **not** in it: nix does not see them, so they cannot change what is
deployed. It is not `git diff HEAD`: that would run git's diff machinery (textconv, external
diff drivers, filters) which the checks never run in a repository they do not trust. The plan
(and `u`'s dialog) shows `HEAD`'s first 12 digits and, for a dirty tree, `dirty` with the
digest's first 8.

When the digest cannot be computed (too big, too slow, not readable) the plan says so in a
warning. If the **plan** had none, a turn compares the commit only and says so (in the machine's
log for `U`, in the status bar for `u`). If the plan **had** one and a turn cannot make one, the
changes are not known to be the ones confirmed, so that machine is refused ("could not be
checked"). Not covered, as for the status check itself: a tracked file marked assume-unchanged or
skip-worktree (git reports the tree clean, so there is no digest). A `clan` run that commits to
the fleet repository itself (generated vars) moves `HEAD` too: the next machine is then refused,
and running `U` again is the answer.

The question is `update luna to 0a1b2c3d nixos-system-luna-…? y/N` for a machine that is not **public**.
For a machine marked public (`machines.<m>.public = true`, see Configuration) it is `type luna,
then Enter`: `y` is just a letter there, only the machine's exact name confirms, and Esc
cancels. Each stage is a question of its own (the "checking" dialog, then the dialog with what
the checks found, a refusal or a warning included): a key typed before the frame that shows it
is discarded, so a key pressed while the checks ran counts for none of them. Everything is
decided again at the moment you confirm, so a refresh that happened while the dialog was open
cannot let a refused update through; and if it changed the pending system, nothing is deployed
and the checks run again for the new one.

### Could this update lock you out?

For a NixOS machine auspex compares the options that matter for getting back in, between the
commit the machine runs and the fleet as it is now: sshd, the firewall and nftables, the
network (interfaces, routes, gateways, networkd), authorised keys, and tailscale, zerotier and
WireGuard. The list is `auspex_domain::access::OPTIONS`.

Only the named fields leave nix. No private key, preshared key or password is selected.
Firewall rules and sshd's `extraConfig` leave as lengths and digests. A key file in the store is
read by nix and leaves as one digest per key. No digest is shown.

A key is the same key wherever it is written: moving it between the config and a key file is no
change. Its comment is not part of it, its options are.

The dialog asks as it opens and says `checking` until the answer is in. A **lockout-class**
change makes you type the machine's name, and is red on a public machine:

- ssh off, or an sshd port or your login port closed or narrowed
- none of your login user's old keys kept, or password login off with no key
- your user refused, or auspex cannot tell (`extraConfig`, `AuthenticationMethods`, a
  pattern in `AllowUsers`, where keys are looked for)
- a changed interface, route or gateway, or a VPN removed
- a port you may come in on forwarded elsewhere, or reverse path filtering made strict
- any other change of firewall rules or nftables tables

Some keys removed is a warning. So are accept rules added, and accept rules removed for a port
that is not sshd's, your login port or a VPN's. In `extraConfig`, the lines the sshd module
writes before the first `Match` are not judged.

It never makes anything easier. "Cannot compare" is a warning too, never "no change". An option
that throws, or a key file that cannot be read, is named as not compared. A type error that nix
cannot catch fails the whole side.

A `y` before the answer asks once more, and the next one goes ahead without it. `d` shows every
change under `access`. `U` evaluates nothing: it skips a machine already found lockout-class and
says how many machines were not compared.

It costs two `nix eval` runs, only when the dialog or `d` asks, under `timeouts.diff` and
`eval.max_memory_mb`. Answers from a clean tree are reused while the tree is unchanged. The
dialog never shows an answer about another tree than the one it looked at: it asks once more,
then says the fleet keeps changing. The look at the tree after the two evaluations has at least
5 s of its own; if it fails all the same, what was found still counts (a lockout asks for the
name), the dialog says the tree may have changed, and the answer is not reused.

The deployed commit's lock file has to have all its inputs and be up to date with its
`flake.nix`, or it is "cannot compare": nix would read a missing one as it is today. auspex asks
`nix flake metadata` for this before the two evaluations (see `D` in the config inspector for
which lock files that refuses).

**No network.** `git` may use only the `file` protocol, nix's downloads go to a proxy that is
not there, and nix may build nothing. Mercurial is not run: the `hg` nix finds is one of auspex's
that only fails, and where that one cannot be run (a temporary directory mounted `noexec`) nix is
not started. An input that is not in the store is "cannot compare".

Limits: the login user and port are the target's, else `root` and 22 (`~/.ssh/config` is not
read). Firewall reachability is judged from the options, not from custom rules. Submodules are
left out at the deployed commit. The tables `nixos-fw` and `nixos-nat*` are not read, so a chain
added to one by hand is not seen. A port closed in `allowedUDPPorts` is only shown, a VPN's
own included. `--json` does not carry the comparison.

The status bar names the running action and, at the end, how it ended. A deploy that fails at
ssh says so, and what to change (`nixos-rebuild` strips `SSH_AUTH_SOCK`; an agent with many keys
makes the server give up). After an update the machine is probed and evaluated again.

Every `u`, `b` and `X` is a row in `$XDG_STATE_HOME/auspex/log.sqlite` (start, end, result, exit code
and a short summary, never the output: the last stderr lines of a failure or a cancel (which can include whatever a failing script printed there), the fixed text `exit 0, N lines` for a success; see the schema in `crates/auspex-effects`). If the log
cannot be written the status bar says so; the action is not affected.

**Quitting during an action** asks `an update of luna is running; quit and stop it? (an activation already under way on the machine may complete) y/N`. `y` (or a
second `Ctrl-C`) kills the whole process group, waits until it is gone, logs the row
`cancelled` and only then exits; a third `Ctrl-C` stops waiting for that answer (the shell still
gives the kill up to 5 s to finish). `SIGTERM`, `SIGINT` and
`SIGHUP` take the same path without the question.

### What would the update restart?

**Tab in the update dialog** asks for a preview, after saying what it does: it builds the pending
system here, copies it to the machine and runs that system's
`switch-to-configuration dry-activate` there as root. Only `y` starts it. It switches nothing and
sets no profile or boot entry, **but the dry run does run things on the machine** (see below). It
never runs by itself, from `U`, `--json` or a refresh.

1. Root is checked on the machine (root, or `sudo -n`, which fails rather than ask).
2. `nix build` **here**, whatever `deploy.buildHost` says. The result must be the system the dialog
   showed, so the update finds or gets exactly this build. Where the inventory names another build
   host, or none, the question says so.
3. **What the dry run would run is read from the built system**, before anything is copied. Only
   these are let through, by name and content: nixpkgs' `users` script, sops-nix's secrets steps,
   and nixpkgs' `switchInhibitors` and `no-nix-channel` pre-switch checks. Anything else is no
   preview, naming it. In particular clan's `password-store` and `age` secret backends are refused:
   their installers call themselves dry-activatable and replace the live secrets. So are snippets
   and checks your fleet defines, and a `sops-install-secrets` that is not a compiled program.
   Of `bin/switch-to-configuration` only the line naming its checks is read: a fleet that
   replaces that script is not noticed.
4. `nix copy --to ssh-ng://[user@]host --no-check-sigs --substitute-on-destination <system>`, with
   `BatchMode=yes`, no control master, and the target's port and options in `NIX_SSHOPTS`.
5. The dry run, limited to 120 s **on the machine** by `timeout`.

The answer lists what would be stopped, restarted, reloaded and started, stops and restarts first.
Units that can cut you off or matter most are marked with why (`sshd`, the network daemons, the
firewall, VPNs, k3s and kubelet, `docker`, `display-manager`). A line auspex does not know is shown
as it is. Not in the list: **user units**, what only a reboot brings in (kernel, initrd, kernel
parameters), and services that restart because a secret changed under `sysusers` or `userborn`.
`j`/`k` scroll, `u` asks about updating the previewed machine, `q` closes; Tab in the next dialog
shows it again. The answer is dropped when the fleet is read again or the machine's pending or
deployed system changes.

**What still happens on the machine, as root:**

- the `users` script, which resets the modes of `/root` and `/home`;
- sops-nix decrypts the **pending** system's secrets into a new directory under `/run/secrets.d` and
  leaves them there, and removes `/run/secrets` if it is not a symlink. The live secrets are not
  replaced;
- `/run/nixos` (the directory, the switch lock, the dry activation's own lists), a sync of the
  store's filesystem, syslog;
- the closure stays in the store, with no garbage collector root.

clan generates a missing var before it builds, which can give another system than the previewed
one. auspex says so when the vars tab (`v`) last showed one missing.

**The switch lock.** If you stop or quit during the dry run, or it times out, or the connection is
lost, it may go on for up to 130 s and holds the lock, on which an update fails half-way. auspex
then refuses `u`, `X`, `U` (for that machine) and a new preview until the time is over. Another
auspex, or a `clan machines update` by hand, does not know.

There is no preview, and the update stays possible as before, when the machine is a Mac or of
another system than this one, the fleet repository has uncommitted changes (clan builds such a tree
without its dirty revision), the dry run would run something not on the list above, the machine
cannot be reached, root needs a password, the build or copy fails, or the script exits non-zero,
prints more than 256 KiB, or never says it got to the activation.

The preview is an action: one at a time, under the fleet's lock, stopped by quitting, its output in
the Log tab. The action log records it as a `build`, with "preview" in its detail.

The disk check of `u` asks the machine which paths of the pending closure it has already (one
`nix-store --check-validity`), so that what a preview copied is not counted twice. It asks only
over a shared ssh connection that is already there, never opening one for this; without one the
estimate is as if nothing had been asked.

## Rebooting a machine: `X`

`X` (action `reboot`, remappable) asks
`reboot luna? Nothing is cordoned or drained. Type luna, then Enter. Esc cancels`. The name
is typed for every machine, public or not, and `y` never confirms. It needs no evaluated system, so
a broken evaluation does not stop a reboot.

It is refused in observe mode, for a machine that is not in the inventory or has no usable ssh
target, for a frozen machine (and every machine while it is unknown which are frozen), for a Mac
(**not supported yet**), while an action or an update of all runs, and for a machine whose address
is unknown, still being resolved or **shared with another machine** (the name would reboot
whatever answers there). The dialog warns when the machine is a Kubernetes node (a tag with a
`[rolling.<tag>]` that uses the cluster), when its booted kernel and initrd are already the current
ones, and when its last probe did not answer. At the Enter all of it is decided again, the freeze
file is read again, and the fleet lock is taken and held until the end, as for `u`.

**What it does not do: nothing is cordoned or drained**, and it does not wait for the node to be
`Ready` afterwards. On a Kubernetes node, drain it yourself first.

First the machine's boot id is read, on its own; if that fails, nothing was asked. Then a
constant script on stdin to `/bin/sh -s` prints the boot id again and runs `systemctl reboot` as
root, else `sudo -n systemctl reboot`, **once**: nothing retries it. Once that script is on its way,
auspex says "not asked" only if the script itself reports that it stopped before asking, or that
`sudo` or `systemctl` could not be run. Unless one of them could not be run or reported an error,
auspex then waits up to `update.ready_timeout` (10 minutes), asking
every `update.poll_interval` over a **new** ssh connection each time (`ControlPath=none`, so your
agent may be asked), until the machine answers with a boot id other than the one first read. It ends
in one of:

| End | Log row says | What it means |
|---|---|---|
| succeeded | `rebooted` | it answers with a new boot id |
| timed out | `asked for, and it is not back` | `ssh` ended with success after the boot id came back, and no new one was seen in time: look at the machine |
| timed out | `may or may not have been asked for` | any other end of `ssh` (it lost the connection, was killed or was cut off), and no new boot id was seen in time: look at the machine |
| failed | `reported an error` | `sudo` or `systemctl` said no (a password wanted, an inhibitor). They say the same when a shutdown is already under way, so the machine may still reboot: check it. auspex does not wait |
| failed | `could not be run` | the machine has no `sudo` or `systemctl` to run (exit 126 or 127): nothing was asked |
| failed | `not asked for` | the connection or the first read failed, or the script stopped before asking: nothing was asked |
| cancelled | `not asked for` | you quit before the script was sent |
| cancelled | `may or may not reboot` | you quit after the script was sent: check the machine |
| cancelled | `goes ahead` | you quit while waiting, after `systemctl` had accepted the reboot: only the waiting stops |
| failed | `may be rebooting` | auspex itself failed while the reboot was under way: check the machine |

`--demo` scripts the reboot and runs nothing.

## Updating everything: `U`

`U` updates every machine whose row says `↑` (an update pending), minus the frozen ones, and asks
**one** question for all of it. Before it opens, auspex looks at the cluster (which one, and its
nodes) and at the fleet repository (one `git status`), and the question carries what it found:

```
update 6 machines:
cluster: context rke2 (https://10.0.0.1:6443); every kubectl call is pinned to it
fleet repository: HEAD 1a2b3c4d5e6f
rolling taghmata (one at a time; each node must be Ready before the next): luna → mars → sol → terra
no rolling tag: alfrost, cerberus
at most 1 machine updating at once over the whole run (parallel = 1)
skipped genetor: frozen
warning: the fleet repository has uncommitted changes to 2 tracked files: the update deploys them, …
each machine is checked at its turn: a refusal skips it, the first failure stops the whole run (only an update already begun finishes), and a fleet repository that is not as it was at the y (a new warning, another commit, other uncommitted changes) refuses it
update 6 machines as listed above? y/N
```

The plan is shown whole or not asked: a pane too small for it says "terminal too small to ask".

**One auspex updates a fleet at a time.** The `y` takes an exclusive lock on the fleet (an
`flock` on a file of its own in the state directory, `update-<digest>.lock`, 0600), held for the
whole roll and for each `u`. A second `U` or `u` from another auspex is refused, naming what the
holder is doing (`not updating: another auspex is updating this fleet (…): pid 123: update
all`). The kernel drops the lock when the process ends, so a crash cannot leave it behind. A run
with no usable state directory has no lock to take, and then the freezes are unknown and nothing
can be updated anyway.

That lock is **per user, per machine and per checkout of the fleet**, not global: it lives in the
state directory of the user running auspex and is keyed by the fleet's canonical path (or by the
flake reference as written). Two operators, one operator on two machines, a second checkout of the
same fleet, and a remote flake reference beside a local checkout each take a different lock and are
**not** kept apart by it.

**One machine at a time, over the whole run.** `update.parallel` is the most machines in their
turn at once, rolling groups and the others together; a turn lasts from the checks until the
machine is healthy (and uncordoned), so nobody starts before that. **It changed:** it used to
count only the machines with no rolling tag, with groups running beside them, and it defaulted
to 2. A configured value is still accepted and now means the whole run.

**Rolling is configuration**, with two tags built in: `k8s-master` and `taghmata`. Machines with
either of them are **one group**, so no two of them ever update together, whatever the number and
with no `[rolling]` at all. `[rolling.<tag>]` gives such a tag settings (`kubernetes`, `drain`,
`etcd`; by default none) and cannot turn the rule off. **The built-in rule checks nothing in the
cluster**: for the node and etcd checks, `taghmata` still needs `[rolling.taghmata]` with
`kubernetes = true` and `etcd = true`. Name the other tags whose machines must never update
together:

```toml
[rolling.taghmata]     # machines with this tag update one at a time
kubernetes = true      # check node state in the cluster before and between machines
drain = false          # cordon and drain before, uncordon after (default false)
drain_timeout = 600    # kubectl drain's --timeout, seconds (default 600)
etcd = false           # RKE2 control plane: every etcd member must be healthy before a machine goes out (default false)

[update]
parallel = 1           # machines updating at once, over the whole run (1..16, default 1)
ready_timeout = 600    # wait for an updated machine to be healthy, seconds (default 600)
poll_interval = 5      # seconds between looks while waiting (1..60, default 5)

[kubernetes]
kubeconfig = "~/.kube/config"   # default: $KUBECONFIG, then ~/.kube/config
```

A `[rolling.<tag>]` with no keys is a rolling tag with the defaults (home-manager writes an empty
`rolling.<tag> = { };` as that table; it is not pruned like an empty section).

Machines that share **any** rolling tag are one group and never update at the same time, and the
relation chains: a machine tagged `a` and `b` joins everything tagged `a` with everything tagged
`b`. (On the fleet this was written for, `taghmata` is the RKE2 cluster, `fabricator` its control
plane and `skitarii` its workers; all four machines are etcd members, so two at once could cost
the quorum.) A group is one machine after another in name order. With a number above 1, groups
run beside each other and beside the machines with no rolling tag, **except** that every group
with a machine that is drained or waited for in the cluster shares it: at most one machine of all
those groups is out of service at a time (they have one kubeconfig, and one etcd). The plan says
how many run at once.

**The checks are the group's, the drain is the machine's.** `kubernetes` and `etcd` come from every
machine of the group, **in the run or not**: a machine that is left out (frozen, up to date,
without the tag) never weakens the checks of the others, or the cluster's one-at-a-time rule. So
the plan needs the kubeconfig even when only a left-out machine asks for the cluster. `drain` and
`drain_timeout` are each machine's own, from its own tags. A machine that asks for nothing itself
has neither built-in tag and is no node of the cluster (a load balancer sharing a rolling tag,
say) does not get the group
refused: the group still holds the cluster and the cluster's (and etcd's) health is checked before
its turn, but no node of its own is checked or waited for, and the plan says so in a line naming
it; if its node is there when its turn comes, it is checked and waited for like the others. A
machine that asks for the cluster itself and is no node refuses the group, and so does one with
`k8s-master` or `taghmata` in a group that uses the cluster: a control plane that has dropped out
of the cluster is not a load balancer.

**Groups are the whole fleet's**, then cut down to the run: a machine that is left out (frozen, up
to date, without the tag) still keeps apart the two it joins. The cluster check reads every node,
so a node outside the run that is `NotReady`, cordoned or silent still refuses or stops a group
that uses the cluster.

**A silent machine holds a built-in group back** (a group with `k8s-master` or `taghmata`). If any
machine of it, anywhere in the fleet, is not known to be up, the plan refuses the group and names
the machine: it may be down, and one more out could cost the quorum. The plan says which it is: no
answer to the last probe, still being probed (ask again), or no usable ssh target (the group stays
refused until the machine has one). If one does not answer
at its turn, the rest of its group is skipped; nothing was done to it, so the other machines go
on. Other rolling tags refuse only the silent machine itself.

### Updating one tag: `:update tag=<tag>… [parallel=<1..16>]`

The same run as `U`, over the pending machines that have **every** one of the tags (as `:filter`
reads them; an unknown tag gets `:filter`'s answer). `parallel=` is the number for that run only,
and `:update parallel=3` with no tag is `U` with that number. A bare `:update` explains itself and
does nothing; unknown or repeated words are refused. The question names the tags, the number at
once, every machine, what is skipped, and in one line how many other machines have an update
pending. `:filter` does not change what is updated. A `y` given after the fleet was read again
(a refresh, a config change) is refused: ask again. Freezes, `public`, the tree checks, the fleet
lock and quit are `U`'s.

**Each machine is checked at its turn, as `u` checks it** (the fleet tree as it is then, the
closure's size and the free disk, the duplicate-address rule, the freeze file once more right
before `clan` starts), and then:

| What happens | Result |
|---|---|
| the checks, or the freeze, refuse it | **skipped; the roll goes on** with the next machine |
| a warning about the fleet repository that was not in the plan the operator confirmed (someone edited the tree, or its upstream, after the `y`) | **refused**, the roll goes on |
| the fleet repository stands on another commit than the plan showed (a `git pull`, or a commit then pushed: no warning changes), or its uncommitted changes are not the ones it showed (the same files saved again), or the changes cannot be fingerprinted now though they could be at the plan | **refused**, with a sentence naming both commits, saying the uncommitted changes changed, or saying they could not be checked; the roll goes on (and the next machine is held to the same plan, so is refused the same way) |
| the checks warn about the machine itself (unknown closure size or free disk) | written into the machine's part of the Log tab; it goes on |
| it is marked `public` (its name has to be typed) | left out of the plan: update it with `u` |
| it does not answer a probe at its turn | refused: its health afterwards could not be told from before. In a built-in group the rest of the group is skipped too |
| the cluster is not healthy when its turn comes (see below) | **the whole run stops** |
| `etcd = true` and a member's etcd is not ready, or cannot be read, when its turn comes (see below) | **the whole run stops** |
| `clan` fails, a drain or an uncordon fails, or it does not become healthy | **the whole run stops**: nothing more starts (see below) |

**After a failure nothing starts.** A machine whose update has begun (`clan` is running, or it is
being waited for or uncordoned) finishes. One that is still being checked is skipped; one being
drained has its drain cancelled, is uncordoned and is not updated (an uncordon that fails is named,
`LEFT CORDONED`). Those not started are skipped. Each says `not started: <machine> failed (…)`.

**Kubernetes** (`kubernetes = true`, or `drain` set). auspex talks to the API with your `kubectl`
(on `PATH`; a supervised child like every program it runs) and a kubeconfig on this machine, not a
client of its own and not `kubectl` over ssh.

- **One cluster, named.** Before the plan, `kubectl config view --minify` says which context the
  kubeconfig points at; the plan shows it and its API server, and **every later call is pinned to it**
  (`--context=<name>`): a `kubectl config use-context` in another terminal, or a shared kubeconfig
  whose current context is another cluster, cannot send a drain elsewhere.
- **Before the roll,** any node that is `NotReady` or cordoned refuses the group (listed as
  skipped, with the reason), and so does a machine that is no node of the cluster (a node is named
  like its machine). So does a node that says `Ready` but whose kubelet has gone quiet (below).
  A machine that **is** a node of the cluster but has no rolling group, or only a group that does not
  use the cluster (neither `kubernetes` nor `drain`), could update beside the cluster's group; the
  plan says so in a `warning:` line naming it (and its group), and does not refuse anything. It
  looks at the machines of this roll only, and at node names as the cluster lists them.
- **A kubelet that has gone quiet is not healthy.** A node whose kubelet stopped keeps
  `Ready=True` for about 40 s before the node controller flips it, so a kubelet that has missed
  three 10 s lease renewals still looks `Ready`. A `Ready` node whose **lease** (`renewTime`;
  the condition's own heartbeat is rewritten only every few minutes and says nothing about a live
  kubelet) is **more than 25 s older** than the newest lease of any node in the same read counts as
  not healthy (two missed renewals plus a margin for the read's own timing; the usual jitter of a
  renewal or two is well inside it): it refuses the group in the plan and stops the run before the next
  machine, with a sentence naming the node, the age and the node that is the reference (`node mars
  is Ready, but its kubelet has been silent for 30 s by luna's clock (the newest lease in this
  read)`). The age is node against node, never against this machine's clock, so a skew between the
  desktop and the cluster does not matter. 25 s is fixed, not a setting. **The nodes' own clocks
  must agree within a few seconds**: a node whose clock runs ahead makes every other node look
  silent (when more than one is flagged the last sentence says that the reference clock may be the
  wrong one), and a node whose own clock runs ahead can be silent that much longer before it is
  flagged. A cluster in which every kubelet went quiet at once looks healthy by this rule alone.
  A `Ready` node with no lease while others have one is refused too (`has no lease, so its kubelet
  cannot be vouched for`). When no lease can be read at all the check is skipped, and the machine's
  Log line says so.
- **Before every machine** that uses the cluster, the nodes are read again (so also right after the
  `y`, for the first of each group, however long the plan sat on screen): any node that is `NotReady`
  or cordoned, **whoever cordoned it**, stops the whole run, and a node is drained only when it was
  schedulable a moment ago, which is what makes it auspex's to uncordon. A node someone else
  cordoned is never drained or uncordoned by auspex.
- **etcd** (`etcd = true`, off by default; implies `kubernetes`). On RKE2 a control-plane node is an
  etcd member, and taking one out while another member is down can cost the quorum even though every
  node is `Ready`. With `etcd = true` auspex reads the etcd static pods (`kubectl get pods -n
  kube-system -l component=etcd`, one per member) and the nodes' `node-role.kubernetes.io/etcd`
  label, in the plan and again **before every machine of the group**: every labelled node must have
  an etcd pod that is `Running` and `Ready`, otherwise the group is refused in the plan, or its next
  machine fails (**the whole run stops**) before anything is cordoned or drained. The rule is stricter
  than the quorum on purpose: *every* member, not "enough", and it applies to any machine of the
  group, members or not. What cannot be told counts as unhealthy: a pod list that cannot be read, no
  node with the label at all, an etcd pod on a node without it. After an update the machine is not
  done until its own etcd pod is `Ready` again (as well as its node), so the last machine of a
  group is checked too. Set `etcd = true` on the tag of an RKE2 control plane; leave it off on a
  cluster without etcd pods in `kube-system` (k3s with sqlite, a managed control plane, external
  etcd), where it could never pass.

  **Verify before you rely on it.** Pod `Ready` is the kubelet's view of the etcd container's
  *readiness probe*. Whether RKE2's probe reflects the member's health in the cluster, or only that
  the process answers, was not checked against a real cluster (auspex's tests use a fake `kubectl`).
  Check it once on your own control plane: `kubectl -n kube-system get pod etcd-<node> -o yaml` and
  read `readinessProbe` (and `startupProbe`), and compare with what happens to the pod when a member
  is stopped. Known gaps even then: a node whose kubelet died keeps a `Ready` pod for about 40 s;
  a member that is not a labelled node (a learner, a removed node) is invisible; and a member that
  goes down while the machine being updated is switching is noticed at the next turn.
- **Between machines** the roll waits until the updated machine runs the system that was deployed,
  has **no failed unit that it did not already have** when its turn began (a baseline probe, compared
  by unit name: a unit that was failed before is not the update's doing, a new one is, and
  `degraded` is accepted only when every failed unit is in the baseline), systemd is past `starting`,
  **and** its node is `Ready` **with a heartbeat newer than the one it had when the wait began**
  (a lease newer than its recorded lease, or the `Ready` condition's `lastHeartbeatTime` newer than
  its recorded one; `kubectl get leases -n kube-node-lease`): `Ready=True` stays true for about 40 s
  after a kubelet stops reporting, so a switch that restarts rke2 for 20 s would otherwise pass on the condition it
  had before. `Unknown` is not `Ready`. A kind of heartbeat that could not be recorded when the wait
  began (the lease read failed, or the node had none) is recorded by the first look that has it, and
  proves nothing itself: only a later one of the same kind does, because a lease and a condition are
  rewritten at very different rates and must never be compared with each other. It polls every `update.poll_interval` (default 5 s, never above
  `update.ready_timeout`) up to `update.ready_timeout`; a kubectl that fails or a node that is not in
  the list is "not yet", never "healthy". (Each node's heartbeat is compared with **its own** earlier one, recorded when the wait began, so no clock is
  compared with another: not this machine's with the kubelets', in either direction, and not one
  node's with another's. A node that was already back when the wait began shows its next heartbeat
  within about 10 s.)
- **Drain** (`drain = true`): `kubectl drain --ignore-daemonsets --delete-emptydir-data --timeout
  <t>s` before the update, uncordon after the wait. Off by default because a NixOS switch does not
  reboot the node and RKE2's containers survive a restart of the service.
- **When a node is put back and when it is not.** After a failed or timed-out drain, or a quit before
  the update started (that is, before `clan` is spawned: resolving the fleet's pinned `clan` can take minutes and counts as before), the node is **uncordoned** (nothing was done to the machine). After a failed
  update or a machine that never became healthy, and after a quit while its update or its wait was
  under way, the node **stays cordoned**: the machine may be half updated or broken, and workloads
  must not return to it unasked. That is said in the Log tab, the status bar (`LEFT CORDONED: luna`),
  the machine's row of the action log, and, whenever auspex leaves, on stderr after the terminal is
  restored, each with the command, pasteable as it stands (the kubeconfig auspex used, quoted when
  it needs it): `kubectl --kubeconfig /home/me/.kube/config --context rke2 uncordon luna`. If an
  uncordon that auspex owes cannot be made, the machine is failed and says the same.
- `kubernetes.kubeconfig` takes a leading `~/` like `flake`; with no setting `$KUBECONFIG` is used
  when it names exactly one absolute path, else `~/.kube/config`. auspex never reads the file:
  `kubectl` does.

**The Log tab (`L`)** has the roll's own run first (the plan, one line per machine as it ends: `luna:
done`, `mars: refused: …`, `sol: skipped: …`, the totals) and one run for each machine (the checks'
warnings, the drain, `clan`'s output, the wait, the uncordon). A machine that was **drained** or
started has one row of the action log (kind `deploy`; there is no kind for a drain), opened at its
drain, whose detail says it was drained, what `clan` said, and how the machine ended (`done [node
drained first]`, `failed: … node luna is left cordoned …`); one that was refused or skipped before
that was never tried and has none.

**Quit, signal, panic.** `q` asks (`an update of all machines is running (1 of 6 over; now: luna,
alfrost); quit and stop it? …`). On `y` nothing new starts, the running `clan` processes are
cancelled (their process groups are killed and reaped), a drain in progress is cancelled and its
node uncordoned, a node whose update was under way stays cordoned and is named; auspex exits when
every machine has ended. A second `q` and a termination signal (SIGTERM, SIGHUP, SIGINT, SIGQUIT)
do not wait for the question: the roll is stopped the same way within 20 s (a second signal cuts
that wait short), and then **auspex itself runs `kubectl uncordon` for every node it cordoned for
an update that had not started**, one at a time, each bounded at 15 s, with a plain process. That
runs after the 20 s and before auspex cancels what is still in flight, so the core's own uncordon
of the same node may be running beside it: two uncordons of one node do no harm, and a node the
core's one gave back is not reported as still cordoned. The action-log rows still open are closed
after that, naming only the nodes really left cordoned, with the command that uncordons each. If auspex leaves before a row of the action log is completely written (the log did not answer within the 5 s a quit waits, or the write failed while quitting), it says after the terminal is restored, below the cordoned nodes, which actions the history may miss or may show as "interrupted", with their real result where it is known (`action log: the update of luna may be missing from the history (the log did not answer in time)`). **A terminal nobody reads** (Ctrl-S, a frozen multiplexer) does not hold any of this up: once auspex is ending, a terminal that takes nothing for 2 s is given up on, and what auspex would have printed on leaving may be lost. The nodes still cordoned are in the action log; the other lines (why a panic or a draw failure ended the run) are nowhere else, and the exit code is what is left. What a panic does depends on the thread it
happens on. **On the loop thread** (the one that runs the interface) auspex is gone: the panic hook
gives the terminal back (bracketed paste off, raw mode off, the main screen), the message is
printed, and the hook runs the same last-resort uncordon, each node bounded at 10 s, with no wait
for the roll. If a panic in a task came first, its message is printed too (`a panic in a task came
first: …`). **On any other thread** (an adapter's task or a helper) the hook touches neither the
terminal nor a node and prints nothing over the screen. It records the first message and the run
ends **in order, as for a signal**:
the status bar says `a task panicked, so auspex is stopping the run`, the roll is stopped within the
same 20 s (the screen is not redrawn meanwhile, and in raw mode Ctrl-C is a key, not a signal: send
SIGINT or SIGTERM from another terminal to cut the wait short), a drained node is uncordoned, the
last resort runs as above, auspex gives the terminal back, and it prints `a panic in a task ended
the run: <message>` (one line, escape sequences removed, at most 240 characters) and exits 2. The
default panic output, with its backtrace, is not printed over the screen: the message is in that
line. A panic that arrives while a `q` or a signal is already ending the run is printed too (`a task
panicked during the run`); the exit is 2 if it would have been 0, and stays 128 plus the signal
after a signal. A panic after the exit report was made (a task that outlived the reap grace) is
printed as any panic is, and makes the exit 2. A panic inside the core itself, while a task delivers
an answer to it, takes the core down: auspex cannot ask it to stop the roll, so it cancels what is
running and uncordons what it holds itself, says so, and exits 2. Only the first panic's message is
kept. The request of a task that panicked is answered as a failure (`internal error: …`), so the
core is not left waiting for it and a cancelled drain gets its answer and its node is uncordoned,
for: the one-shot effects (probes, lookups, the machine list, previews, checks, waits), the
evaluation, the cluster calls, an update or build (a panic after `clan` was started is a failure,
and the node stays cordoned and is named; before, it is a refusal), the freeze file's reads and
writes and its last look before an update. **Not covered:** the synchronous part of acting on an
answer (taking the fleet lock, registering a node, finding ssh), the fleet lock, `s`'s request,
the timers and the action-log writes. A panic there still ends the run in order, but the core's
request is answered only by the stop, up to 20 s later, and then the shutdown gives back what was
cordoned. **While `s` has the terminal**, neither kind writes an escape sequence into your ssh
session; a panic on the loop thread still runs the last-resort uncordon and prints its message as
plain text, and one in a task is printed as text, recorded, and ends the run when ssh ends (ssh is
never killed for it). `--plain` and `--json` have no terminal and no cordon: the default hook
prints the panic to stderr, and a panicked task answers its request as a failure.
What could not be given back, and what is left cordoned on purpose, is printed with the commands.
While a roll runs, `u`, `b`, `r` and `A` say so and do nothing.

## Freezing

A frozen machine is never updated: `u` refuses it, and `b` (which changes nothing on any machine)
does not care. There are two ways to freeze one.

- **`f` in the TUI** keeps the freeze in `$XDG_STATE_HOME/auspex/state.toml` (else
  `~/.local/state/auspex/state.toml`), not in `config.toml`: a home-manager config is a read-only
  store symlink. The file is keyed by the fleet flake's canonical path, so two fleets do not share
  freezes, and is private (directory 0700, file 0600) and written atomically. Delete it to forget
  every freeze.
- **`machines.<m>.frozen = true` in `config.toml`** (home-manager: `programs.auspex.settings.machines.<m>.frozen`)
  freezes declaratively. **`f` cannot undo it** (the notice says so): remove the setting and
  switch.

A freeze is applied the moment `f` is pressed, and saved beside it; if the save fails the machine
stays frozen for this run and the notice says it was not kept. It stays frozen, whatever a later
save answers, until you unfreeze it (`f`, then `y`: the file never held it, so nothing has to be
written), and the next save that works writes it into the file too. An unfreeze is applied only once it
has been saved (the file is what the next run believes), so a failed unfreeze leaves the machine
frozen and says so.

**Two terminals on one fleet.** Each auspex reads the file when it starts, and reads it again at
the `y` of every update and once more right before `clan` is started: a machine frozen from the
other terminal in the meantime is refused (`luna is frozen; f to unfreeze`) and the ❄ appears here
too, and an update whose file cannot be read at that point is refused too. The list does not
redraw other terminals' freezes until then (or until your own next `f`). What a terminal knows
only grows: a freeze it has seen stays until its own operator unfreezes it, so a machine
unfrozen in another terminal stays frozen here until you restart or unfreeze it here too (which
fails safe).

**The key is the fleet's path.** Freezes are filed under the fleet flake's canonical path
(`path:` and `git+file://` spellings of a plain directory are the same fleet as the directory).
A fleet that is **moved or renamed is another fleet**: its freezes are not found under the new
path (they stay in the file, under the old one), so freeze again, or edit the key in
`state.toml`. A reference with a query (`?dir=`) or a remote host is keyed as written.

**When it is not known which machines are frozen, nothing is updated.** If the state file is
corrupt, was written by a newer auspex, or there is no usable state directory (neither
`XDG_STATE_HOME` nor `HOME` is absolute), the freezes made with `f` are *unknown*, not none: the
status bar says `freezes unknown: u and f refused`, `u` is refused for every machine (a guess
of "nothing is frozen" would update the machine you froze), and `f` is refused too, so a corrupt
file is not overwritten nor a newer one downgraded. Fix or delete the file and restart. Freezes in
`config.toml` still apply, and a build is unaffected.

`--json` carries `frozen` (a boolean) on every machine, and `frozen` among its `badges`, for both
kinds of freeze. **When the freezes made with `f` are unknown, `frozen` is only what the config
declares, and the report says so in band**: an entry in `errors` with `kind` `freezes_unknown`
(and the run exits 1, as for any fleet error). A script that updates "every machine whose `frozen`
is false" must check `errors` first. The JSON version stays 1: the kind is new, as an unknown
`kind` is for any reader of version 1.

## Installing

Run directly with `nix run git+https://forge.noosphere.uk/manjo/auspex`, or add
auspex to your fleet flake:

```nix
inputs.auspex.url = "git+https://forge.noosphere.uk/manjo/auspex";
```

Without `inputs.auspex.inputs.nixpkgs.follows = "nixpkgs"`, auspex uses its pinned
devenv-nixpkgs (import-from-derivation evaluation and potentially a second glibc).
Following your nixpkgs avoids that pin's evaluation cost but changes the derivation
and can require a full rebuild instead of a cache hit.
A `path:` reference to a Git checkout does not work with the template's source
fileset; use `git+file:` or a plain path instead.

Import its Home Manager module (no Home Manager input is required by auspex):

```nix
{
  imports = [ inputs.auspex.homeManagerModules.auspex ];
  programs.auspex = {
    enable = true;
    settings.flake = "~/clan/fleet"; # ~/ is your home directory; a path value is not copied to the store
    settings.timeouts.probe = 10;
    # stylix.enable = true; # optional, requires Stylix colours
  };
}
```

The module installs `auspex` and writes only configured settings to
`~/.config/auspex/config.toml`. With no settings, it leaves that file unmanaged.
`stylix.enable` selects a generated Base16 `theme.toml`, unless you set another
`settings.theme.file` (then no unused theme is written); without a theme, auspex uses
the terminal's ANSI colours. A hand-written config works without Home Manager.
A leading `~/` in `settings.flake` or the selected theme path uses Home Manager's home directory.
The package is also available as `packages.<system>.auspex` (and `default`);
`overlays.default` adds `pkgs.auspex`.

## Configuration

`~/.config/auspex/config.toml` (or `--config PATH`) accepts:

```toml
[ssh]
control_persist = 600 # seconds; 60..3600

[timeouts]
ssh_connect = 5      # TCP connection timeout; 1..60 seconds
ssh_approval = 60    # authentication/agent approval, per host; 5..600 seconds
probe = 10          # script execution, after authentication
settle = 120        # global refresh deadline, including approval
diff = 120          # one machine's package preview, and the checks before an update; 1..86400 seconds (see below)

[alertmanager]      # firing alerts per machine (see Alerts); omit it and nothing is asked or shown
url = "http://alertmanager.example:9093"

[diff]
enabled = true      # false: never query a closure; package_diff stays null

[behind]
files = true        # false: no count of the commits that touch a machine's files (see Commits behind)

[ntfy]              # messages to your phone (see Notifications); url and topic together, or neither
url = "https://ntfy.example.org"
topic = "fleet-4f9c2e"              # 1 to 64 of A-Z a-z 0-9 _ -; anyone who knows it can read it
token_file = "~/.config/auspex/ntfy-token"    # optional; only if the server needs one

[notify]
desktop = true      # notify-send when auspex's window is not focused (default true)

[machines.alfrost]
public = true       # updating it asks for its name to be typed, not y (default false)
[machines.luna]
frozen = true       # freeze it declaratively: `u` refuses it, `U` skips it, `f` cannot undo it (see Freezing)

[rolling.taghmata]  # `U`: machines with this tag update one at a time (see Updating everything)
kubernetes = true
drain = false
etcd = false

[update]
parallel = 1        # machines updating at once in a whole run of `U` or `:update`

[kubernetes]
kubeconfig = "~/.kube/config"

[forge]             # the CI badge for the fleet's current commit (see CI badge); omit it for no badge
url = "https://forge.example.org"   # https only, no credentials
repo = "owner/name"                 # optional; default: from the fleet checkout's `origin` remote
token_file = "~/.config/auspex/forge-token"   # optional; a read-only API token, never inline

[runners]           # the CI runners tab and status line (see CI runners); omit [[runners.forge]] for none
unit_glob = "gitea-runner-*"
memory_warn_percent = 90

[[runners.forge]]
url = "https://forge.example.org"
scope = "admin"                   # admin | user | org:<name> | repo:<owner>/<name>
token_file = "~/.config/auspex/forge-admin-token"

[runners.hosts.alpha]             # optional caps for the Prometheus figures
cpus = 2
memory = "4GiB"

[runners.machines]                # optional: runner name -> machine name
"alpha-docker" = "alpha"
```

The config file's `flake` and `CLAN_DIR` take a leading `~/` (your `$HOME`; `~user/` is refused);
`--flake` is left to your shell. Precedence: `--flake`, then `CLAN_DIR`, then `flake`, then `.`.

Home Manager exposes the same keys under `programs.auspex.settings`.
A warm control master skips authentication; a cold connection gets a separate approval
allowance, so approving an agent request does not consume the script's probe timeout.
Down hosts still fail at SSH's connect timeout. The status bar counts connecting hosts;
the phase includes DNS and authentication, not just agent approval. Headless mode writes
one connection notice to stderr, never to JSON stdout. A stalled DNS lookup or
authentication can use the entire `ssh_approval` allowance. The global `settle` deadline
still bounds the whole refresh; the loader warns when it is shorter than approval plus probe.

**Why approval prompts come one at a time.** An ssh agent that asks before it signs (Bitwarden,
for one) shows its prompts one after another, and a prompt that is answered after ssh gave up
is wasted. auspex connects to every cold host at once, because most of a connection (the
network, a down host's timeout) needs no agent, but it serialises the *approval window*: a
host's `ssh_approval` window ends that long after the later of its own start and the moment the
most recent connection in this run ended (approved, refused, failed, timed out or cancelled),
and it is worked out again whenever another connection ends. So each answered prompt gives
the hosts still waiting a fresh window, and nine prompts answered a few seconds apart all
land within their windows. A host that is down fails at SSH's connect timeout, in parallel
with the others, and costs nothing extra; a host that stalls without a prompt holds up nobody
and only times out on its own window. Hosts whose master is already up are never involved.
The status bar and the headless note count the hosts connecting, which may or may not be
waiting for the agent. A fleet of N cold hosts needs `settle` to cover the N prompts, answered
one by one. Two limits: the window is per auspex process (a TUI and a `--json` run do not see
each other's connections, so their prompts can interleave at the agent), and auspex assumes that
killing a waiting ssh (on refresh, quit or timeout) withdraws its request from the agent. If your
agent keeps showing the prompt of a client that has gone, the next prompt can appear
behind it.

Masters remain reusable for ten idle minutes by default. Any process running as the
operator can reuse that authenticated connection; the checked, operator-owned 0700
control directory (never a symlink) restricts access to the operator. Increase persistence
only if that longer authenticated lifetime is acceptable.
These SSH connections stay open for up to `ssh.control_persist` idle seconds **after
auspex quits**. Lower the value to shorten that window, or close a known master explicitly:
`ssh -o ControlPath="$XDG_RUNTIME_DIR/auspex/%C" -O exit user@host` (add `-p PORT` for a
non-default port): ssh works out the socket name itself. Without `XDG_RUNTIME_DIR` (or with a
relative one) the directory is `auspex-<uid>` under `$TMPDIR`, or `/tmp`; use that in place of
`$XDG_RUNTIME_DIR/auspex`.

## Alerts

With `[alertmanager] url` set, each refresh asks once for what is firing:
`GET <url>/api/v2/alerts?active=true&silenced=false&inhibited=false&unprocessed=false` (`http` or
`https`, a path prefix kept, no authentication, as for Prometheus; 2 MiB and 5,000 alerts at most).
It needs no `[prometheus]`, and Prometheus needs no Alertmanager. A machine with an alert firing
gets the `⚠` badge and the count in its reason, whether or not it is reachable; the detail panel's
`alerts` row lists them as `Name (severity): summary`, and `--json` has them in `alerts`. The
status bar says `alerts: …`, `alerts: ok` or `alerts: down`. A failed or unanswered request makes
the alerts **unknown** (`alerts: null`, `unknown` in the panel), never "none"; so does an answer that
is not a v2 alert list, such as an alert without a `status.state`. A failed request does not change
the exit status. As for every source, a request still out when the global deadline (`settle`)
expires does: the scan was cut short. Without the section nothing is asked and nothing on screen
changes.

**Which machine an alert is about** is its `instance` label, against each machine's label:
`machines.<name>.prometheus_instance`, else `<name>:9100`. An exact match wins. Failing that, the
host part is compared (`luna:9633`, a second exporter, is luna's), but only when one machine has
that host: an alert for a host two machines share is shown on neither. An alert with no `instance`
label or no `alertname` is neither shown nor counted: it is about no machine, like a cluster-wide
alert or the always-firing `Watchdog`, which would keep the count below from ever being zero.

An alert whose `instance` matches no machine, or a host two share, is on no row. The status bar
counts them, `alerts: 3 unmatched` in place of `alerts: ok`, without naming them: a server also
watches things outside the fleet. If every machine reads `none` next to such a count, the server's
labels differ from the machines' (`luna.example:9100` is not `luna`): set `prometheus_instance`.

## CI badge

With `[forge]` configured, auspex shows one badge for the fleet flake's **current commit** (`HEAD`
of the fleet checkout): the forge's *combined commit status* (Forgejo:
`GET /api/v1/repos/{owner}/{repo}/commits/{sha}/status`). It is the second item of the status bar,
`ci ok 0123abcd` (the badge and the first eight characters of the commit), and the top-level
`fleet_ci` object of `--json`: `{"commit": …, "state": …, "url": …, "reason": …}`, every key
always present, `null` when unknown.

| `state` | status bar | meaning |
|---|---|---|
| `success` | `ci ok` | every status the forge holds for the commit passed |
| `failure` | `ci failed` | a status failed or errored (Forgejo's `warning` too: a commit that is not green must not look like one) |
| `pending` | `ci pending` | a status is still running |
| `none` | `ci none` | the forge holds no status for that commit |
| `not_pushed` | `ci not pushed` | `HEAD` is ahead of its upstream (the same `git status` the update's checks use), so the forge cannot have a status for it; **nothing is asked** |
| `unknown` | `ci unknown` | it could not be found out; `reason` says why, and so does the Log tab (once per reason) and, in `--plain`/`--json` runs, stderr |
| `off` | nothing | `[forge]` is not configured: nothing is read and nothing is asked |

A **dirty** working tree is not a CI state: `HEAD`'s status is shown as it is (the plan of an update
already warns about uncommitted changes). While the request is out the bar says `ci …`.

**One request per refresh, and it never delays a row** (nor does a row delay it). The badge is asked beside
the machine list, not after it: `git rev-parse HEAD`, the update checks' `git status` and, only
when `forge.repo` is not set, `git remote get-url origin`, then one `GET` with the HTTP adapter's
timeout (`timeouts.probe`), its no-redirect rule and a 1 MiB cap on the answer (at most 1,000
statuses). Headless mode waits for the badge like it waits for Prometheus, bounded by the same
global deadline, which makes it `unknown`. Only the *combined* status is read, not the Actions
runs API, and there is one badge for the fleet, not one per machine.

**Which repository.** `forge.repo` if set. Otherwise the fleet checkout's `origin`, in any of
`ssh://[user@]host[:port]/owner/name.git`, `git@host:owner/name.git` and
`https://[user[:password]@]host[:port]/owner/name.git`. If that remote's **host differs from
`forge.url`'s**, auspex does not guess (a mirror, another forge): the badge is `unknown: set
forge.repo`. A password in a remote is dropped by the parser and appears nowhere. A remote that
is not one of these forms, or whose path is not exactly `owner/name` (a forge under a sub-path
cannot be told from a group), says the same.

**The token.** `token_file` names a file holding a read-only API token, read **once, at start**
(a new token needs a restart), sent as `Authorization: token …`. auspex refuses the file, saying
why, when it is **accessible to group or others** (any of the `0o077` mode bits: `chmod 600`), is
not owned by you, is not a regular file, is empty or over 4 KiB, or holds anything but printable
ASCII besides one trailing newline (which is stripped). The check is on the open file, so the
file checked is the file read; a symlink is followed and its target checked. A refused token
makes the badge `unknown` and **no request is made**: asking anonymously instead would hide that
your token is not in use. Without `token_file` the forge is asked anonymously, which is how a
public repository is read. The token is held in a type whose `Debug` is `Token(<redacted>)`, with
no `Display` or `Serialize`; no error quotes the forge's answer (a forge can echo a credential);
every link, transport error (a TLS error names the certificate's names) and line of git's stderr
that reaches the badge is checked for the token, in any case and percent-encoded (repeatedly, up
to a bound), and replaced when it holds it, and git's lines are also sanitised and cut to 300
characters (a copy a forge disguises in a way of its own invention, base64 or a split, cannot be
recognised by any such check); the `Authorization` header is marked sensitive; redirects are not followed, so a forge cannot
send the token on to another host; and a token is sent only over `https` (or to a loopback
address, which only a test uses: `forge.url` itself must be `https`). The token never reaches
`config.toml` through Home Manager either: `programs.auspex.settings.forge.token_file` is a path,
and one inside the Nix store (world-readable) is refused at evaluation.

## CI runners

With a `[[runners.forge]]` configured, `R` opens the **Runners tab** and the status bar says
`runners: 7/8 online, 2 busy, 3 queued`. The tab is read-only: nothing in it acts on a runner (`q`
or `Esc` closes it, the scroll keys move it, every other key does nothing until it is closed).
`--json` carries the same data as `runners` (one entry per runner) and `runner_forges` (what each
forge gave beside rows: its queue, or why it failed).

```toml
[runners]
unit_glob = "gitea-runner-*"   # which systemd units are runner units (NixOS: the default)
memory_warn_percent = 90       # badge a row from this share of its host's memory cap

[[runners.forge]]
url = "https://forge.example.org"
scope = "admin"                # admin | user | org:<name> | repo:<owner>/<name>
token_file = "~/.config/auspex/forge-admin-token"   # read-only; `admin` needs read:admin

[runners.hosts.alpha]          # optional caps for the Prometheus figures
cpus = 2
memory = "4GiB"

[runners.machines]             # optional: runner name -> machine name
"alpha-docker" = "alpha"
```

**Three sources, joined.** A row is `(forge, runner name)`.

1. **The forge** (Forgejo 15 / gitea 1.22): `GET /api/v1/{admin,user,orgs/<org>,repos/<owner>/<repo>}/actions/runners`
   for each runner's `name`, `status` (`offline`, `idle`, `active`), `labels` and `version`, and
   `…/actions/runners/jobs` for the jobs that are waiting. The listing is paged (50 a page) and is
   read until a page is empty or has nothing it has not seen (a forge that ignores `page` is not
   read twice), and is asked with `visible=true`: the API's default is only the runners the scope
   owns directly, and `visible` is what makes `admin` list every runner of the instance (and `org:`
   and `repo:` the global ones that serve them too). A forge answers an empty list as `null`, which
   is read as the empty list it is. Two scopes of **one forge** (`admin` and a `repo:` on the same
   URL, say) list some of the same runners: a runner both list, by the forge's own identifier, is
   one runner, shown once (under the first entry that has it) and counted once. A runner the forge
   gave no identifier is not merged with anything, since names are not unique. **The queues are
   not merged**: each entry's waiting jobs are its own count and the status line adds them, so a
   second scope on the same forge counts the jobs it shares again.
2. **ssh**, NixOS only: the probe lists the systemd services matching `unit_glob`
   (`systemctl list-units --type=service --all -- <glob>`, loaded units only) in the round trip it
   makes anyway. The glob is checked (letters, digits and `: _ . @ - * ? [ ]`, not starting with `-`:
   it is written into a shell script, and systemctl reads options after the verb, so it also comes
   after `--`) and the unit names and states are checked like the failed-unit list's: one
   malformed entry makes the whole list unreadable, never half-believed. So does a list of more
   than 64 units, which is refused and not cut: a cut list read as the whole would hide the runner
   whose unit was cut. darwin reports nothing.
   The default matches what the NixOS module `services.gitea-actions-runner` names its units,
   `gitea-runner-<name>.service`; without a `[[runners.forge]]` the probe lists no units.
3. **Prometheus**, when `[prometheus]` is configured: the host's memory in use (total less
   available) against `[runners.hosts.<machine>] memory`, and its one-minute load against `cpus`.
   **No cap is assumed**: a host with no entry shows no figure and no badge, however full it is.
   The load average is a stand-in for CPU use (it is what the fleet-wide query already carries).

**Joining.** A runner is on the machine `[runners.machines]` names for it, else the machine whose
name it equals or begins with `<machine>-` (the longest such machine). Its unit is that machine's
runner unit whose instance name (`gitea-runner-<instance>.service`, the glob's literal prefix and
systemd's `\x2d` escapes removed) equals the runner's name or its name without `<machine>-`. Failing
that, a machine with **exactly one runner unit** that no runner owns by name gives it to its
**only runner** (the same runner listed by two forges is one runner), or, when there are several,
to the one **named for the machine** (`alpha` on machine `alpha`): that is the common NixOS layout,
one `instances.default` whose unit is `gitea-runner-default.service` and whose runner is named
after the host. Another runner whose name merely begins with `<machine>-` does not take the unit
from it. With several units, or several runners none of which is named for the machine, which is
whose is not known and none is guessed. **A name is the only evidence here**: a forge that lists
every runner it can see (`visible`) also lists strangers' runners, and one named like the machine is
mistaken for it. `[runners.machines]` is how to be sure. A machine whose probe did not report units
has no unit facts and is never called "unit down".

**Badges**, per row (the first three make it red; in `--json`, `badges`):

| badge | when |
|---|---|
| `offline` | the forge says the runner is offline |
| `unit down` (`forge_up_unit_down`) | the forge says online (idle or busy) and its unit is inactive, failed, deactivating or in maintenance |
| `unit up` (`forge_down_unit_up`) | the forge says offline and its unit is active or reloading |
| `memory` (`memory_near_cap`) | the host's memory in use is at or above `memory_warn_percent` of its cap (not red) |
| `forge error` | the forge could not be asked: one row for the whole entry, with the reason |

A unit that is `activating` (starting, or waiting to restart) is neither up nor down, so it earns
no mismatch badge. A forge status the API does not define is `unknown`: not online, not offline.

**What the forge's API does not say, and so the tab does not.** `ActionRunner` has no field for the
job a runner is running, and the waiting-jobs payload has no time at all, so:

- a busy runner is **busy**; which job it runs is not known and is not guessed;
- the queue is a **count** of waiting jobs (those with status `waiting`, or none; an empty list, or
  `null`, is no jobs); there is no "oldest has waited 12 minutes". The request carries no `labels`
  filter, which the API documents as "a comma separated list of labels to search for": **whether
  Forgejo then matches every waiting job or only those whose labels fit the ones given has not been
  checked against a real forge**, and if it is the second the count is of jobs no label filter
  excludes, which may be fewer than are waiting;
- there is **no "job running too long" badge**: the API does not say when a job began. It will be
  added when the API does.

**A failing forge** shows on its own row, with the reason, and never delays a machine row or the
refresh: every request is bounded (one timeout, `timeouts.probe`, for the whole listing and one
for the queue, side by side; 1 MiB a page, 4 MiB for the jobs list; at most 1,000 runners over 20 pages and 10,000 jobs,
counted while the body is read, and past a bound the answer is an error, never a truncated list
that would read as the truth; the jobs list may be 4 MiB, since 10,000 jobs of a few hundred bytes
each do not fit in a page's allowance). The runners and the queue fail independently: a token that may list
runners and not jobs still shows the runners, with the queue `?`. The forge's reason is written to
the Log tab once.

**The token** is read and guarded exactly as the CI badge's (see above): per entry, from its
`token_file`, refused with the reason when others can read it, never quoted, sent only over
`https`, never followed through a redirect. Every reason and every runner name, label and version
the forge sent is checked for it and replaced when it holds it: the text is sanitised first (the
sanitiser removes control and format characters, so a token with one inserted is only the token
once sanitised), checked whole, and only then cut to 100 characters (a token that straddles the cut
would be shown but for its last character), and a text that held it is not shown at all. A refused token makes that entry
a `forge error` row and sends nothing to it.

## Notifications

auspex says when something ends or breaks while you are not looking, from the TUI only: `--plain`
and `--json` never send anything, and `--demo` only writes in the Log tab what it would have sent.

| What | ntfy | desktop |
|---|---|---|
| an update succeeded, failed or timed out | yes | yes |
| a reboot succeeded, failed or was not confirmed | yes | yes |
| an update of all ended (one message, with its counts) | yes | yes |
| a build succeeded, failed or timed out | no | yes |
| machines that answered before are unreachable (one message for all of them) | yes | yes |

Nothing is said about an action you stopped, or one refused before it started (a roll in which
every machine was refused or skipped included). A reboot that failed or was not confirmed is
told even when nothing was asked of the machine: you pressed the key and may have left. "Not
confirmed" means no new boot was seen in time, and the request may or may not have arrived.

**Unreachable** compares two refreshes, so it needs a second one (`r`): the first has nothing to
compare with. auspex only looks when it is refreshed: nothing is watched in between. Any ssh
failure counts as unreachable, so a locked ssh agent or a changed host key can report machines
that are up. A refresh that ran into `timeouts.settle` is not compared, a machine auspex updated or
rebooted during the refresh is left out, and a machine is told once until it has been seen reachable.

**ntfy** is one `POST` to `ntfy.url`, the server's address with no path (JSON publishing: the topic is in the body, never in a URL or
a header), 5 seconds, no retry, no redirect. `token_file` holds an access token, sent as `Bearer`:
read at each message, refused if group or others can reach it or you do not own it, and then the
URL must be `https` (or this machine). A failure is one line in the Log tab and changes nothing
else. Quitting waits at most 2.5 seconds for messages still being sent.

**Desktop** runs `notify-send` (from `PATH`) when the terminal says auspex's window is not focused.
Until it has said anything, and again after `s`, the focus is unknown: then only ends of actions are
shown. A terminal that reports no focus at all stays unknown; inside tmux it needs
`set -g focus-events on`. macOS has no `notify-send`: one line in the log, once.

The text holds the machine's name, the action, the result and how long it took. No command output,
journal, alert, address or store path: **anyone who knows a topic's name can read it**, so pick one
that cannot be guessed, or use a server with access control. The topic is in `config.toml`, so
with home-manager it is in the Nix store too.

## Clan vars: `v`

`v` shows, for the selected machine, every vars generator and its status, worst first: **missing**,
**needs regeneration** (its invalidation hash is outdated), **needs re-encryption**, **ok**, or
**unknown** when clan gave no verdict. `[shared]` marks a shared generator, `[only in clan's
check]` one that nix's list does not have. No value, public or secret, is read or shown. The tab
names `clan vars generate <machine>` or `clan vars fix <machine>` and runs neither.

`J`, `H` and `v` are views of one machine: each opens over the others, and at most one is open.

Two reads, made only when the tab opens or on `r`, never by a scan, `--plain` or `--json`:

1. `clan vars check <machine>`, with the `clan` the fleet's lock pins (the one `u` runs). Only the
   headers and ids of its result are kept; everything else it prints is dropped, and anything
   unexpected after the result's header is reported as "clan printed something auspex does not
   know". A failure before the header (an evaluation error exits 1 too) is reported by exit code
   only: run the command yourself to see why. 10 minutes at most.
2. `nix eval` of `config.clan.core.vars.generators`, mapped to `{ share, files = attrNames files }`,
   within `timeouts.eval` and `eval.max_memory_mb`. If it fails, the problems are shown without the
   full list and marks. `clan vars check` starts its own nix, which has no memory limit.

clan prints an id as `<generator>/<file>`, and either part may hold a `/`, so ids are split against
nix's generator names. An id that reads two ways, or fits no generator of a complete list, leaves
every other generator `unknown`. A file name with a space is shown only if nix lists it. A secret
file of a shared generator reads "missing or no access": clan's record does not say whether it has
no value or this machine cannot read the one it has. Of more than 500 generators the first 500 are
listed.

`check` only reads: it evaluates the fleet (which builds small derivations in the store and fills
clan's evaluation cache) and looks at files; it does not decrypt, prompt, write to the fleet or
commit. It runs with no terminal, stdin on `/dev/null`, no askpass and in its own process group.
One fetch runs at a time. It is cancelled when the tab closes, the machine changes, a refresh
starts or it is asked again, and nothing is asked while an update holds `clan`.

With the age backend, `check` lists every secret var as needing re-encryption when you have no
age identity or recipients configured; `clan vars check` itself says which.

## A failed unit's journal: `J`

`J` (action `journal`, remappable) opens the journal of the selected machine's first failed unit;
pressed again it goes to the next one, round to the first. `q` or `Esc` closes the view. It opens
on the newest line and the scroll keys move it (`k`/`j`, `Ctrl-u`/`Ctrl-d`, `gg`/`G`); every
other key does nothing until it is closed. It is read-only and needs no act mode. A line too wide
for the pane wraps under its own indent, and every row it continues on is marked `↪`, so text
inside a message cannot pass for a new line of the journal.

The query runs only while you ask for it, never at a refresh, over the probe's ssh (same control
master, same approval phase), with `journalctl --no-pager --output=short-iso --lines=200
--unit='<name>'` on stdin to `/bin/sh -s`. It is bounded: 200 lines (an entry
may be several, so fewer entries can show), the newest 256 KiB of output, 1000 characters a line
and 60 seconds. The frame says `cut` when auspex shortened what it received. Entries older than
the newest 200 never arrive, so a full 200 lines start with a note that there may be older ones.
The frame says `partial` when journalctl says this login does not see every message. Closing the view, moving to another unit or a refresh
cancels the query and kills its ssh. So does the refresh of the one machine after an update of it,
which closes its view.

The unit's name is the machine's own word and goes back into a shell, so only a name in systemd's
characters (`A-Z a-z 0-9 : _ . \ @ -`) with a unit type's suffix, at most 255 bytes, is sent;
anything else, a leading `-` included (so the root `-.mount` and `-.slice` cannot be read), is
refused and no ssh is started.

The view says which of these it is: loading; the lines; no lines; no failed unit; the failed
units could not be read; not probed yet; unreachable; the probe failed; a Mac (no systemd,
nothing is asked); this login may not read the journal (journalctl opened no file for lack of
permission, or printed only its "not seeing messages from other users" hint: log in as root or
join `systemd-journal`); or what else failed.

## One unit's journal across machines: `:journal`

`:journal caddy.service` opens that unit's journal from every NixOS machine as one stream in
order of time, each line with its machine's name. `:journal caddy` means the service. A second
word sets how far back: `90s`, `15m`, `2h`, `7d` (one hour by default, 30 days at most). Times
are UTC. A unit name with anything outside systemd's characters is refused before any ssh.

**The order is only as good as the machines' clocks**: each line carries the time its own
machine gave it, and a clock that is off puts its lines in the wrong place among the others.
Lines of the same time are ordered by machine name, and one machine's stay as its journal had
them.

Above the stream is a line for each state, with how many machines are in it and which: waiting,
answered, no lines in that time, no line of it in this journal, may not read the journal, not
waited for, failed (with each machine's reason) and left out. Every machine is in exactly one, so
the numbers add up to the fleet. A Mac, and a machine the probe saw with no installed system, are
not asked and are left out. A filter or grouping on the list changes nothing here: every NixOS
machine is asked. Under the states are remarks on machines that answered: a login that does not
see every message (partial), and lines that could not be read.

**No line of it in this journal** says only what the journal holds now. The unit may not be on
that machine, may never have logged, or may have logged into a journal that has since been
rotated, vacuumed or lost at a reboot (a volatile journal). `journalctl` cannot tell these apart.

The query is `J`'s `journalctl` over the same ssh with the same rights (no sudo), with `--utc`,
`--output=short-iso-precise` and `--since`. Where that prints nothing, it is run once more for
the newest line of all. At most six ssh run at a time, each machine has 60 seconds for both once it
has its turn, and the newest 500 lines and 256 KiB of each are kept, 2000 lines and 1 MiB in all. A
line says where a machine's older lines were left out. Nothing is written to a log or to
`--json`.

The keys are `J`'s where they mean the same (`j`/`k`, `ctrl-d`/`ctrl-u`, `gg`/`G`, `q`/Esc).
`r` asks every machine again (not within two seconds of the last asking while some have not
answered), `x` stops waiting for those. At the newest line the view follows lines as they come
in; once you scroll, the line at the top stays put. If the limit on the whole stream drops that
line, the nearest one in time is shown and the frame says so. Closing ends every ssh.

A systemd much older than the current one may answer `--since` with `--lines` with the *oldest*
lines of the window rather than the newest (checked on systemd 262 only). On such a machine the
view shows the start of the window, and the mark for left-out lines is at the wrong end.

## The flake's inputs: `:inputs`

`:inputs` shows one row for each **direct** input of the root of the fleet's `flake.lock`: its
name, the age and date of what is locked, the short revision, and where it comes from. Inputs with
an unknown age are on top, then the oldest first, then those that only `follows` another. The title
says how many inputs there are and the oldest age; inputs of inputs are only a number.

**An age is the date of the locked commit (for a tarball or a path, of its newest file)**
(`locked.lastModified`), not when the lock was updated and not whether anything newer exists. A date later than this computer's clock is said to be in the
future. `pinned` means the flake itself names the revision (`rev`, or a `ref` that is a full commit
id), so an update of the lock leaves the input where it is.

It reads that one file and nothing else: no network, no nix, no git, nothing written, and it needs
no act mode. A symlink, anything but a regular file, a file over 1 MiB and a name over 1,000 bytes
are refused. Only lock version 7 is read. A remote flake reference, or one with a query such as
`?dir=`, is not followed. At most 500 rows are listed (the oldest).
`r` reads again, `q` or `Esc` closes. It is not part of `--json`.

An address is shown without user info, query and fragment, or as `(hidden)` when it is not certain
where those end: a `/`, `?` or `#` before the last `@`, an encoded `@`, `?` or `#`, or a `:` with no
port number after the host. A path and a ref are shown as written. **Limits:** a token that is part
of a URL's path (a segment, `;token=` or `&token=`) is shown, and so is a password that is all
digits in an address with no `@`.

## A machine's history: `H`

`H` (action `history`, remappable) opens two sections for the selected machine; pressed again it
reads both again. `q` or `Esc` closes it, the scroll keys move it, `Tab` (the `detail` key,
named in the footer) jumps between the two sections, and every other key does nothing until it is
closed. Opening and reading it needs no act mode and changes nothing; `B` on a chosen generation
(see *Rolling back* below) is what acts. Neither a refresh nor `--json` asks for any of it.

**Timeline (from this computer's log).** The newest 100 rows of the action log for the machine:
deploys, builds, reboots, freezes and unfreezes, with when (UTC), the result, how long, who and
from which host, and the fleet commit. `✗` marks the failed, timed-out and interrupted ones.
Actions taken from other computers are in their logs, not here. A deploy row also names the
generation it made and its closure size, when known:

- **What a deploy made** is recorded only when the first probe after the update shows the system
  the update was confirmed for (`u` and `U` alike; there is no extra ssh). A failed or timed-out
  update is recorded too when the machine ran something else before it, and its row says
  `failed, but the machine runs the new system`; a refused or cancelled one is not looked at. If
  the probe shows another system or does not answer, or a refresh or another action came first,
  the row has no generation and no commit.
- A generation is named when its store path is the row's; a path several generations hold names
  them all. A row without a path is matched by `configurationRevision` against its commit, when
  the tree was clean. Never by time.
- **Closure size** is asked only of this computer's store (`nix path-info`, bounded to 10 s,
  after the deploy). A system built on the target is often not here: `closure size unknown`.

**Generations on the machine.** The newest 100 of `/nix/var/nix/profiles/system-*-link` (the rest
are counted as `older not shown`): number, the link's date by the machine's clock (said when that
clock is more than two minutes off), the NixOS or darwin version or else the store name, and
`[current]` (`/run/current-system`), `[booted]` (`/run/booted-system`, NixOS), and for the
generation the system profile points at (NixOS) `[boot default]` when it is also what runs, else
`[profile]`: after a switch that failed, the boot loader may still start the system that ran
before. What the boot loader itself was told, by hand or with `bootctl`, is not read.
When several generations share the running store path, only the one the profile link names is
marked, if it is one of them. A current, booted or profile generation that is not in the
list is named below it (`not listed`).
The query is one constant script on the probe's ssh, using shell builtins, `readlink`, `stat`,
`date` and `sort`; no `nix-env`, no root. It is bounded (256 KiB, 60 s after `timeouts.ssh_approval`
for the connection), and an answer that was cut off is an error, not a shorter list. Only one of
this view's and `J`'s ssh runs at a time: the next waits until the cancelled one has ended. A machine with no answered probe is not asked. Closing
the view, moving to another machine, a refresh, or the machine being probed again after an
update cancels it.
## The config inspector: `i`

`i` (action `inspect`, remappable) opens a full-screen tree of the selected machine's
`nixosConfigurations.<machine>.config` (`darwinConfigurations` for a Mac), evaluated here, from your
fleet flake as it is on disk. The header says which revision that is (`rev abc1234`, or
`rev abc1234 + uncommitted changes`). No ssh, no act mode and no fleet lock: it works while an update
runs, and the status bar still says what that is doing.

Like `J`, `H` and `v` it is a view of one machine: at most one of the four is open, and a refresh,
another machine, the end of an update of its machine or quitting closes it. `J` and `H` open over it
(`v` here shows a hidden value), and `i` opens over them.

| Key | |
|---|---|
| Enter, right, `l` | open a set or a list |
| left, `h` | close it, or go to its parent |
| up, down, page up/down, home, end (and your list keys) | move |
| `/` | filter the names among what is loaded (Enter keeps the filter, Esc clears it) |
| `r` | evaluate the node again |
| `x` | give up an evaluation that has run for 2 s |
| `v` | show a hidden value, or hide it again |
| `p` | where the value was set (see below) |
| `f` | what each file sets (see below) |
| `c` | the option across machines (see below); `D` there: deployed against pending |
| Esc, `q` | leave (`Ctrl-C` quits auspex) |

Opening a node evaluates its children one at a time; nothing below them is touched until you open it.
The children of the node you opened last go first, and a node you ask for with `r` or `v` before
those. A slow one is given up with `x`, or by closing its parent; its row says so and `r` tries again.
With a filter, a matching node still shows everything you open under it.
A leaf shows its value, with the whole of it under the tree. An option that throws shows nix's error
on its own row and the rest of the tree goes on. A derivation shows its name and is not opened, a
function says so, and long strings (2000 bytes), lists (200 elements) and sets (2000 names) are cut,
with the cut shown. Trees are opened to 64 levels.

**Where a value was set: `p`.** A panel about the option under the cursor: its type and description,
its default (or `computed`, with the module's text, when the option only says so), whether it is
defined at all, and the priority that won in words (`mkForce (50)`, `plain (100)`,
`mkDefault (1000)`, the option's default at 1500, any other number as it is). Then every definition
with its file, those that count first, then the overridden ones with their priority, and where the
option is declared (with the line when nix knows it). A path in the fleet shows as `./…`, one in a
lock file input as `nixpkgs: …`; any other path is as nix says it. A node that is not an option (in a
freeform value, a list element, a submodule entry) shows the nearest option above it and says so.

From 100 columns the panel is beside the tree, below that over it. While it is open the tree does not
move: the movement keys scroll the panel, `r` asks again, `v` shows or hides a secret's values, `x`
gives up a slow answer, `f` goes to the files of its definitions, and Esc, `q`, left or `p` closes it. It is one request in the same
`nix repl`, with the same time, memory and output limits, asked field by field, so a field that
throws shows its error and the others stay.

In a set whose type settles priority entry by entry (`attrsOf`, `lazyAttrsOf`, a freeform type) the
priority, the definitions and the overridden ones are those of the entry the node is. Where that
cannot be worked out (a list element, a type auspex does not know, an older module system) the panel
says they are of the whole option and that single entries may have been overridden. An option with
`apply` changes its value after merging: the panel says so, shows the option itself rather than a name
or index below it, and for an alias or a renamed option names the target. For a secret-looking path a
type that names values (an `enum`) is withheld with the rest.

nix keeps only the winning definitions. To find the others auspex collects the modules once more,
with the already evaluated `config` as their argument, and follows each definition to the option;
`config` is not evaluated a second time, though what a module computes for itself is computed again
when a definition's value is read. To shorten an input's paths auspex works out its store path from
the lock file, which writes a small `.drv` file to the Nix store; nothing is fetched. It checks the result against the winners nix
reports: when they differ, when a module or a definition throws, or when the configuration does not
keep what this needs, the panel says the overridden ones are **not known**, which is not the same as
`overridden: none`. Inside a submodule, an entry overridden as a whole (`users.users = mkForce …`)
is not listed. The first panel of a view collects the modules; later ones reuse them.

**What a file sets: `f`.** "What does this file do to this machine?" `f` lists the files of the
modules that take part: the fleet's own first, then those of lock file inputs, then any other name.
nixpkgs' own modules, about 1,900 of them, are behind `a`. In a panel, `f` offers only the files of
its definitions, and goes straight to the file when there is one. Modules without a file show as nix
names them (`<unknown-file>`); a module written inside another carries that file's name and is
counted as inline. A file imported with arguments (`(import ./x.nix "a")`) is not in the list: nix
gives its options to the importing file. A submodule's own modules are not in the list either.

Choosing a file lists every option path its `config` sets, one row each, with whether it **counts**
or is **overridden**, and the priority in words. The walk stops at an option: `systemd.services` is
one row, which names the entries the file gives there, and says single ones may be off or overridden.
A row may also say `not set: its condition is false` (an `mkIf`), `an alias of …: look there`,
`no option of this name`, `taken by the freeform type`, `cannot be walked` or `not known`; a condition that throws shows nix's
error on its row. A file that sets nothing (it only declares options or imports others) says so, and
one that also declares options says that too. `imports` and `freeformType` are not options and are
not rows; `_module.args` is one, marked as the module system's own. An option that is hidden and
has no description is often only an old name, and its row says so.

Values are not read for the list, but a mark evaluates the conditions and the outermost form of
every definition of that option. Where one of those reads the output of a derivation, **that starts
a build**, with no key pressed for it: the rows near the cursor are marked on their own. The marks
that take seconds (`assertions`, `warnings`, `system.systemBuilderCommands`, `system.build`) are
asked only with the cursor on the row.

Enter on a row goes to the option in the tree, `p` opens the panel over the list, `/` filters,
`r` asks again, and Esc, `q`, left or `h` goes back one step (panel, a file's rows, the list, the
tree). The list of rows is found first and the marks after it, those near the cursor first. The
file list is the list you left when you go back to it. A changed flake drops the chosen file.

**One option across machines: `c`.** On an option (in the tree, in its panel or on a file's row) `c`
shows one row per machine of the list, the inspected one first as the reference, with the value and
what it is beside the reference:

| | |
|---|---|
| `equal`, `differs` | said only of two whole values; a set's names are compared in order, a derivation by its output path, a path as text |
| `not set` | the option itself says it has no definition, and nix that it has no value |
| `no such option`, `not there` | this machine has no option of the name, or has the option without that entry |
| `hidden` | behind a secret-looking name: not asked for, and nothing is said of whether it matches, until `v` |
| `not known` | with the reason: it failed, holds a function, is too large (64 KiB, 4000 values or 64 levels), or needs a download or a build |
| `waiting`, `evaluating`, `not asked` | not there yet; a run asks 32 machines and `r` asks the next |

`equal` compares how the values are written, so it is stricter than nix's `==`: `1` beside `1.0`
`differs`. Two values that differ only in an invisible character, or only past the end of a cut
line, look the same beside `differs`; the value under the rows does not scroll, and there is no
entry-by-entry diff, so open a smaller part of a large value and compare that. `not set` is only
said where it can be checked: an old name of an unset option, an unset option inside a submodule or
one whose name needs quotes is `not known` with nix's words. A float that is infinite or no number is `not known`. `not set`,
`no such option` and `not there` are said of a secret-looking path before `v`: they tell whether
there is a value, not what it is.

Each machine is evaluated by a `nix repl` of its own, one after the other, with the inspector's time
and memory limits, so a run takes about as long as loading the flake once per machine. These repls
**neither fetch nor build** (the rules of the option diff of the update question and `d`): a machine that would need either is
`not known`. Neither runs Mercurial: `nix` finds an `hg` of auspex's that only fails, so a flake that
needs `hg` run (an `hg` flake input or `fetchMercurial` that is not in the store yet, or a fleet that
is itself an `hg` repository) cannot be compared. The tree's own repl is not under those rules. If the flake changes during a run every
verdict becomes `not known`. `x` leaves the machine being evaluated, `r` runs again, Esc goes back
and ends the evaluator. `c` on a group of options says to open one. Nothing is compared unless you
press `c`: not from `--json` and not from a refresh. It only reads, so it takes no lock and ignores
freezes and act mode.

**Deployed against pending: `D`.** In the comparison, `D` shows the option for the machine under
the cursor (the inspected one unless you moved) twice: `deployed`, the flake at the commit the
machine runs, as the reference, and `pending`, the checkout as it is now, uncommitted changes to
tracked files included. The title names the commit; it is read when `D` is pressed, so a deploy
during the run cannot mix two. `D`, Esc, `q`, left or `h` go back to the machines, whose run goes on.

The verdicts are those of the comparison, with these additions:

- A machine that was not observed, records no revision or one that is no commit id, was deployed
  from a tree with uncommitted changes, runs nix-darwin, or whose commit is not in the local fleet
  checkout (auspex does not fetch it; a shallow clone lacks the older ones) shows `cannot compare`
  and the reason. So does a fleet that is not a local git repository. It is never "no change", and
  nothing is guessed from the closure.
- A deployed commit whose lock file does not have all its inputs shows `cannot compare`: nix
  would take the missing ones as they are today. So does one with an input that cannot be locked,
  such as a repository with uncommitted changes.
- So does a lock file that is not up to date with its `flake.nix`, as nix sees it: one with an
  input `flake.nix` no longer has, or (as far as is known) a relative `path:` input as an older
  nix wrote it, though nothing is missing from either.
- In a shallow checkout the number of commits (`self.revCount`) is not known to nix, on either
  side. In any other checkout the deployed side has the count of its commit; a tree with
  uncommitted changes has none. So in a shallow checkout with uncommitted changes
  `self.revCount or 0` is 0 on both sides, and `equal`.
- Each side has its own copy of the fleet in the store, and its own lock file. A value that names
  its own copy (`toString ./file`) is compared with that path replaced: if the two are then alike
  it is `not known: same place in the source, maybe other content`. A derivation made from a file
  of the fleet, or a text like `baseNameOf ./.`, `differs` whenever the source does, as for nix.
- If one side fails, its row says why, the other keeps its value, and there is no verdict.
- The checkout is looked at before the two sides and after them; if it changed in between, both
  rows are `not known`. A pending value has no verdict until that second look.
- `v` does not carry over from the machines to `D`, nor back.

It asks `nix` four times, one after the other (the checkout, the two sides, the checkout again),
under the comparison's rules: no fetching, no building, no `hg`. The first look also asks
`nix flake metadata` of the deployed commit, for its lock file.

**Secrets.** A value whose name, or an enclosing name, looks like a password, passphrase, secret,
token, private or preshared key (`psk`), API or access key, credential, cookie, has `pw` as a word,
or a word ending in `pass` (`passFile`, `smtpPass`, `dbpass`; not `bypass`, `compass`, `trespass`) shows `hidden` and is not even read from the evaluator until you press
`v` on it. In a comparison `v` covers the whole run on screen; a set that holds a secret-looking name
anywhere is hidden whole. In the panel its definitions, the overridden ones too, and its default are not read until
`v`, and its errors say only that they are hidden; the description is the module's own text and is
shown. An error of such a node says only that it is hidden. That is by name only: a secret under an innocent name is shown like any value, on your own
terminal. Values never reach the action log, any other log, `--json` or a notification, and auspex
never reads a file the configuration points to (a path is shown as text).

**Error texts.** nix itself may print a value in an error, or the source lines around it. auspex
cuts that down on arrival, for every node: it keeps the message's first line and the `file:line`
positions that are in the Nix store or a flake (a configuration's own message can hold lines shaped
like positions), and drops source excerpts, traces, definition values, the values nix's own messages print,
and quoted text that is not a file path or a name, with all that follows it. When quotes do not pair
up, all from the first one goes. What can still show:

- a value the configuration's own `throw`, `abort` or `assertMsg` writes **without quotes**;
- a **name**: what is quoted after words such as `option` or `attribute`, or a `/nix/store/…` or
  `.nix` file path, even where a configuration put a value there.

There is no switch for the raw text; run `nix eval` yourself to see it.

**The evaluator** is one `nix repl` child per view, started by `i` and killed, with its process group,
on leaving, on quit, and when a request passes `timeouts.eval` (300 s) or prints more than 1 MiB; the
next request starts a new one. `eval.max_memory_mb` caps its heap (`GC_MAXIMUM_HEAP_SIZE`). The flake
is loaded once when the view opens (the progress line says so, and it can take a minute on a real
fleet), so after editing it, leave and open the view again: `r` re-evaluates the same snapshot. A new
`nix repl` (after a timeout, a crash or `x`) loads the flake again; unless its revision or hash is the
same, the tree is reloaded from the root, with what was open still open, and the view says so. Like
any evaluation it can build what the configuration imports from derivations. `--demo` has a small
made-up tree.

## Rolling back: `B`

In `H`, `Tab` moves the keys between the timeline and the generations; on the generations the
scroll keys move a cursor (`›`), and `B` (action `rollback`, remappable) asks about the generation
under it. A `[gone]` generation has no system left in the store. `B` is an action like `u`: act
mode, the machine's name typed, the freeze file read again, the fleet's lock, one action at a
time, a `rollback` row in the action log, a notification, the Log tab. A frozen machine, a
generation that runs already, is gone or is not listed, and a Mac are refused with the reason (for
a Mac, with the command to run on it: `sudo darwin-rebuild --switch-generation N`).

The dialog shows both generations (number, date, version, commit), the chosen store path, the
address rules `u` and `X` have, and whether the kernel differs from the booted one. When the
system profile does not point at what runs (as after a switch that failed) it says that too, and
what runs can then be chosen, to put the profile back. **The fleet's code stays as it is**: the
next update deploys it again.

On the machine: `nix-env -p /nix/var/nix/profiles/system --switch-generation N`, then that
generation's `switch-to-configuration switch` under `systemd-run`, in the unit `nixos-rebuild`
uses. The unit's output goes to the journal, which auspex follows: the switch holds no pipe to
the ssh, so it goes on when the connection is lost.

Before either, the script checks, and otherwise changes nothing:

- it is root (nothing asks for a password; `sudo` is never used) and systemd runs;
- no switch is running: `nixos-rebuild`'s unit, and clan's `clan-switch-*` and `clan-boot-*`
  (which is also how `u` deploys);
- the lock every `switch-to-configuration` takes (`/run/nixos/switch-to-configuration.lock`) can
  be had; it is held over the checks and `nix-env`;
- generation N still is the confirmed store path and a NixOS system, and the profile and the
  running system are still what the dialog showed;
- that system's pre-switch checks pass. When critical components differ (`switchInhibitors`) a
  live switch is refused, and auspex names the command for switching at the next boot.

While a preview of the machine runs, or a cancelled one may still hold that lock, `B` is
refused (with the time left), as `u` is.

The dialog also says that the generation's ssh access is not compared (the update's lockout
check says nothing about an older system), and, when the profile is ahead of what runs, that a
deploy may be under way. Generations from before about NixOS 25.05 cannot be rolled back to from
here: their `switch-to-configuration` has no `check`.

**The first try on a real machine.** Take one with a console you can reach, not a Kubernetes
node, router or DNS, with nobody deploying. Deploy a harmless change with `u`, so the generation
before it is close. As root over ssh, see that `echo "[$NIXOS_NO_CHECK]"` is empty, that
`command -v flock systemd-run journalctl` finds all three, that `<old
system>/bin/switch-to-configuration check` exits 0, and note
`readlink /run/current-system /nix/var/nix/profiles/system`. Keep a second root ssh with
`journalctl -f -u nixos-rebuild-switch-to-configuration` open. Try a refusal first: `flock
/run/nixos/switch-to-configuration.lock sleep 120` there, then `B`; both links must be unchanged.
Roll back, check both links, `systemctl --failed`, the boot loader's default, that
`/run/auspex-rollback.result` ends in 0 and that `H` says `[current] [boot default]`; reboot once;
`u` forward again. Only then try cutting the ssh master during a switch. By hand if it goes wrong:
`nix-env -p /nix/var/nix/profiles/system --switch-generation N`, that system's
`bin/switch-to-configuration boot`, then a reboot; or the boot menu.

**What this leaves open.** The switch takes the lock itself, so the script releases it just
before: a switch that another program starts in that moment runs, and auspex's fails with the
profile already moved. A deploy that has set the profile and not yet started its switch is seen
only by the profile.

Success is said only when the machine is then seen running the chosen path with no switch
running. After a lost connection the unit must also have recorded that it ended with status 0;
otherwise auspex says it is not known and names `journalctl -u
nixos-rebuild-switch-to-configuration`. After a failed switch it says what runs, where the
profile points, and that **what boots next is not known**: nothing is undone, and the boot
loader is installed only if the switch got that far. Cancelling or quitting stops auspex's part
only: a switch already started goes on.

### The offer after an update

After an update (`u`, or a machine of `U` that failed) the machine is looked at four times over
`timeouts.settle` seconds (`0` turns this off). If units fail that had not failed before, or it
stops answering, one line says so:

```
luna: 2 units failed after this update. B: roll back to generation 57
```

The generation named is the one that ran **before this update**, found by its store path. `u`
reads it as its checks start; when it could not, the line says it is from the last probe and may
be old. When it is not known or no longer listed, the line points to `H` instead. `B` opens the
same dialog, never the action.

The watch **never asks for an ssh approval**: it looks only over a connection that is already
there, and otherwise the line says the machine was not looked at (`r`: refresh). A machine that
does not answer cannot be rolled back over ssh: the line says so and names the way by hand (an
older generation in the boot menu, or the console). After a failed update whose machine was never
seen on the new system, it says that whether the update reached it is not known.

Every later probe is compared with what had failed before, so a refresh can raise the line as
well as take it away. `Esc` drops one line (the selected machine's, else the first); a new update
or rollback of the machine drops its offer, a reboot does not. Nothing is ever rolled back by
itself.

## Commits behind

For each machine that reports a deployed revision, the detail panel says beside it how that commit
stands against `HEAD` of the local fleet checkout: up to date, N commits behind, or diverged (N
behind, and M commits that `HEAD` does not have). `--json` has `commits_behind`
(`{"behind", "not_in_head", "dirty"}`) and, when that is `null`, `commits_behind_unknown` with the
reason. Unknown is never shown as 0. The reasons:

- no revision set: the machine needs the `configurationRevision` module (shown at the end of Package preview);
- the revision is not a full commit id (40 or 64 lowercase hex digits, with or without `-dirty`;
  nothing else from a machine is ever given to git);
- the commit is not in this checkout: a pull may help;
- the checkout is a shallow clone, where a count would be too small;
- the fleet is not a local git repository;
- the flake reference has a query (`?dir=`, `?ref=`, …): what it names may not be the
  checkout's `HEAD`, so nothing is counted;
- `HEAD` of the checkout has no commit;
- git failed or did not answer within `timeouts.probe`.

`HEAD` is the checkout's, as it is evaluated: **uncommitted edits there are not commits**, so a
machine can be "up to date" and still have an update pending. auspex never fetches, so commits
you have not pulled are not counted. Replace refs and grafts are ignored: the history counted is
the one that was committed. For a plain path to a nested flake, every commit of the repository
counts. A machine deployed from a dirty tree is counted from the commit it was built on, and the
panel says it was deployed with uncommitted changes. The count never changes a machine's status.

At most 4 counts run at once, apart from the slots of probes and cache lookups. A count still out
at `timeouts.settle` is unknown for that machine and does not make the scan timed out. On Linux
git runs under a 512 MiB address-space limit, as elsewhere in auspex; macOS has no way to set
one, so these commands (capped in output and bounded in time) run without it there.

### Commits that touch a machine's files

Beside "12 commits behind HEAD", "4 touch files this machine imports": how many of those commits
change a file the machine's configuration is made of. It is measured: `nix-instantiate -v`
names every Nix file it evaluates, and the ones under the fleet's own source are the machine's.
`--json` has `commits_touching_files` and, when that is `null`, `commits_touching_files_unknown`.

**What the number covers: imported Nix files, and `flake.lock`** (a new input changes every
machine). Files that are only read as data (`readFile`, `readDir`, `fromJSON`, copied sources,
such as a secret or a config file a module installs) are not named by nix, so **a commit
outside the number can matter too**. The list is that of the current checkout: a file deleted
since the deployed commit is not in it, so a commit that only deletes files does not count (the
commit that removed the import does). A rename counts by its new name. An ordinary merge does
not count; a merge with a change that differs from every parent does. Commits are read from
`<deployed>..HEAD`, so for a diverged deployment only `HEAD`'s side is counted. When a commit
in the range changes a symlink or a submodule the answer is "a commit changes a symlink or a
submodule, so it is not known": nix names what a link points at, git names the link. `HEAD`
there is the one "behind" was counted against; if the checkout moved since, the answer is "the
checkout changed; refresh".

**The cost: one more evaluation per machine that is behind, after each change of the fleet.**
It is asked only for a machine that is behind and evaluated, after the scan has settled, one
machine at a time, at the lowest CPU priority (`nice 19`), and a refresh, an action or a quit
cancels it. On Linux its address space is limited to `eval.max_memory_mb`; macOS has no way to
set such a limit, so there only `timeouts.eval` bounds it. The list is cached beside the
evaluation under the same key, so an unchanged checkout pays once, and a failure is remembered
for the rest of the session. `--plain` and `--json` start no evaluation: they use a cached
list, or say "not computed", and wait at most 30 s for all of them together. Unknown is never
0: among the reasons, a nix that does not print the files it evaluates (the message is not a
stable interface), a failed or timed-out evaluation (`timeouts.eval`), a worktree that changed
during it, or a history too large to read (16 MiB of names). `behind.files = false` turns it
off.

## Package preview

For a machine whose update is pending, auspex shows **what** would change, nvd-style: the
packages added, removed and changed between what it runs and what the fleet evaluates to,
with the kernel, systemd, glibc and nix called out and major-version bumps counted. The
detail panel shows the headline, the critical changes with their versions, a count of the
other major-version changes, then the counts of added, removed, changed, rebuilt and
unversioned packages; `d` opens the full, scrollable list (`j`/`k`, `Ctrl-d`/`Ctrl-u`, `gg`/`G`;
`q` or `Esc` closes it). `--plain` ends a pending machine's line with the headline; `--json`
carries the whole preview as `package_diff` (see `auspex_domain::report`).

Two lists of store paths are compared, and both queries write nothing to the store:

- **What the machine runs:** `nix-store --query --requisites /run/current-system`, over the
  same ssh control master the probe opened: no new approval prompt while the master is up, and
  through the same approval phase when it is not. It works on nix-darwin too. Its output is
  capped at 4 MiB; a line that is not a store path is dropped and counted.
- **What the update would run:** only when the binary cache already has the pending
  toplevel (the `cached` badge). If the path is valid in the local store, `nix-store --query
  --requisites` locally; otherwise `nix path-info --recursive --store <cache> <path>`, which
  writes nothing to the local store (nix keeps its own narinfo cache under `~/.cache/nix`; the
  query passes `--option narinfo-cache-negative-ttl 0` so a path that is missing right now is
  not remembered as missing for an hour). A pending toplevel that the cache says it does not
  have is reported as `not_cached`, with no network call (so is every update-pending machine
  when no cache is configured, and the panel says which); a cache lookup that failed is a
  `failed` preview, because nobody checked. A preview is built from what exists, never from a
  build. Each closure's own system must be the one the scan saw (the probe's
  `current_system`, the evaluation's out path), or the preview is `failed` ("the machine
  changed system while it was being queried").

A query that fails or runs out of `timeouts.diff` makes that machine's preview `failed`, with
the reason; it never changes the machine's status or fails the scan. A refresh cancels
queries still running. `timeouts.settle` does not cut a preview short: the queries start late
in a refresh, so headless mode waits for them, at most `timeouts.diff` after they were
requested. Both are backed by a deadline in the core itself, `timeouts.settle` plus
`timeouts.diff` after the refresh started, at which a preview still out is cancelled and
`failed` ("timed out"): headless mode therefore waits at most `settle + diff` for the scan
(240 s by default), then at most 30 s for the cached counts of files (270 s in all), and never
depends on an adapter answering. Previews have their own small pool of
query slots (8 queries at once, each of the two queries of a machine taking a slot of its own),
separate from the 32 shared by probes and cache lookups, so a slow preview cannot hold up
another machine's `cached` badge. `timeouts.diff` starts when a query gets its slot; a preview
that never got one before `settle + diff` is `failed` ("no preview slot became free"). Set
`diff.enabled = false` to switch the feature off.

Stamp deployed machines with the **fleet's** revision, not auspex's:

```nix
# In a NixOS module:
imports = [ inputs.auspex.nixosModules.configurationRevision ];
# In a nix-darwin module:
imports = [ inputs.auspex.darwinModules.configurationRevision ];
```

Both imports expect the fleet's `self` in module arguments (Clan provides it;
otherwise set `specialArgs = { inherit self; };`). Alternatively import
`inputs.auspex.lib.mkConfigurationRevisionModule self` to capture it explicitly.
An explicit `system.configurationRevision` overrides the module's default.

## What this app is not

auspex has one shell, in Rust, and will never have another. So the core carries none of the
template's multi-shell machinery: no `Facet` typegen, no `codegen` binary, no `ffi.rs`, no
`boltffi.toml`, no `cdylib`/`staticlib`, no wasm32 pass, and its Justfile has no
code-generation or native-platform recipes.
