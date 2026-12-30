# `auspex-effects`

auspex's adapters: everything that touches the outside world. The ssh probe, the machine
list (`nix eval`), the evaluation (`nix-eval-jobs`), the eval cache, which `clan` binary
the fleet pins (`clan`: built from its lock, never taken from `PATH`) and running it, the two actions
(`act`: `clan machines update` for one validated machine, and a local `nix build`, both streamed),
a failed unit's journal over ssh (`journal`), a machine's system generations over ssh with the log's timeline and a local closure size (`history`), a reboot over ssh, asked for once, and the wait for a new boot id (`reboot`), a rollback to an older generation over ssh and the look at what the machine then runs (`rollback`), Prometheus, the alerts Alertmanager says are firing (`alertmanager`), the forge's combined commit status (the CI badge: `forge`) and its runners and queue (`runners`), the vars tab's `clan vars check` and generator names (`vars`: read-only, no output kept beyond names), the narinfo
"cached" badge, DNS, an ntfy message (`ntfy`) and a `notify-send` (`desktop`), and the local action log (`deploylog`, a SQLite database whose schema is a
documented contract: see "The action log" below). This crate is the only one in auspex with tokio.

**Admission rule:** a function belongs here when it *obtains* something: it runs a process,
reads or writes a file, asks a server, or resolves a name. It takes everything as arguments,
hands what it got to `auspex-domain` to be parsed and judged, and returns the domain's value.
Parsing and status rules stay in `auspex-domain`, and deciding what to ask stays in the Crux
core. This crate never depends on the core: the TUI shell maps each core `Effect` to a
function here.

Every function has a timeout and takes a `CancellationToken`. A cancelled call kills the
whole process group of anything it spawned, reaps it, and returns `Err(Cancelled)`. No
process is run through a shell, no program is found through a relative `PATH` entry, and
no name or path is spliced into argv or Nix source: the crate rustdoc and each module say
how.

**The shell must handle `SIGHUP`, `SIGTERM`, `SIGINT` and `SIGQUIT`**: create one
`auspex_effects::Termination` before the first child is spawned, keep it for the whole run
(never recreate it in a loop), and when its `recv` fires, cancel every token, drop the
runtime and exit. Children run in sessions of their own, so nothing else stops them if
auspex is killed by a signal.

Plain filesystem flake references are normalised to `git+file://<repository>?dir=<flake>`
inside Git repositories. Inventory and evaluation receive the same reference: the Nix CLI
and `builtins.getFlake` otherwise disagree about plain paths. Untracked, ignored and `.git`
files are excluded, as for `nix build .#…`: a new machine module must be `git add`ed before
auspex evaluates it. Explicit `path:` references retain path semantics and are not cached.

The cache hashes HEAD, index records (including assume-unchanged/skip-worktree flags),
tracked worktree contents and modes, the flake directory, and `flake.lock`. Results stream
immediately (tracked files over 1 GiB in total are not hashed, and that run is not cached), but successful results are written only after a second key matches the first.
An edit during evaluation leaves that run uncached. This is a before/after consistency
check, not an immutable snapshot; edits that are reverted before the second key are not
detected.

On Linux, git runs through util-linux `prlimit`, which sets the 512 MiB address-space limit
**before exec**; the dev shell, pure CI and the installed package supply it (the package
compiles the store path of `prlimit` in as `AUSPEX_PRLIMIT`, so nothing needs it on `PATH`
and no child's `PATH` is changed; the dev shell and CI find it on `PATH`). Without it, or on
another platform, there is no caching. If auspex itself was started under a hard
address-space limit below 512 MiB (`ulimit -v`, `LimitAS=`), which a process cannot raise,
git is not run and the note names that limit; it is not clamped to it. A hostile `.git/` costs
at most that limit and a 2-second git timeout per refresh. The index listing is capped at
64 MiB.

Git settings are part of the key where they change what nix reads as modified, so the
recorded revision (`configurationRevision`) cannot differ under one key: `core.fileMode`,
`core.symlinks` and `core.ignorecase`, and the CRLF filter's inputs `core.autocrlf`,
`core.eol` and `core.safecrlf`, when they are not the defaults, and the **bytes** of the
attributes files outside the tree that libgit2 reads (`$GIT_DIR/info/attributes`,
`core.attributesFile` or its default `~/.config/git/attributes`, and `/etc/gitattributes`), a
symlink followed. git runs without its `GIT_CONFIG_*` variables, so it reads the files nix's
libgit2 reads. `core.trustctime=false` means no caching, with a note: nix then trusts the
index's stat data (size, mtime, inode) and may read a rewritten file as the committed one, which
no key built from the bytes can follow. What is not covered: a configuration file that libgit2
reads and git does not; and, in the run guard only (a setting changed and put back during one
scan), a system git configuration compiled in at another path than `/etc/gitconfig`.

When a machine's error names a file below a `…-source/` store path that exists in the
worktree but is untracked, the Log tab (stderr when headless) says why nix cannot see it, once
per file: a new module has to be `git add`ed. Only for a path that is not in the index and
only when the line says the file is missing, so a module-system error that names a tracked file
gets nothing. The check is one `git ls-files`, run with the same git program as the key. On
Linux it runs under the same 512 MiB limit; where there is no launcher for it (macOS, the
platform with no caching) it runs without one, since its output is capped and it only gates
this hint. On Linux without `prlimit` there is no note. A tracked absolute symlink to a file
outside the tree, read under `--impure` (which this crate needs for a dirty `git+file` flake),
is outside the key; so is anything else an `--impure` evaluation reads from outside the flake.

The default ssh control directory is `$XDG_RUNTIME_DIR/auspex`, else `auspex-<uid>` in the
temporary directory; on macOS, where that directory is too long for a socket path, `/tmp/auspex-<uid>`.
It is created 0700 and refused unless it is ours, 0700 and not a symlink, so a shared `/tmp`
does not make it shared.

Evaluator machine-list files require a private directory (0700, owned by this user, not
a symlink), but have no SSH socket-path limit. SSH control directories still have the
45-byte limit.

Tests: `tests/ssh.rs` (fake `ssh` scripts, control-directory checks), `tests/nix_fake.rs`
(fake `nix` and `nix-eval-jobs`), `tests/nix_fixture.rs` (the real tools against
`tests/fixtures/flake`, skipped where `nix` or `nix-eval-jobs` is missing),
`tests/cache.rs` (temporary git repositories), `tests/cache_key.rs` (what git may read, and
what the key must tell apart), `tests/cache_hostile.rs` (a fleet repository,
cache directory or `flake.lock` prepared by someone else), `tests/signals.rs` (auspex itself
signalled), and `tests/http.rs` (Prometheus, Alertmanager and narinfo against a server on 127.0.0.1, and TLS with an untrusted
certificate from `tests/fixtures/tls`).
The freeze state file's tests (`src/freeze/tests.rs`) are unit tests too, each in its own temporary
directory; a test build panics if one asks for the real state file.
None contacts a machine or the network beyond loopback. The action log's tests are unit tests
(`src/deploylog/tests.rs`, which re-run the test binary for the multi-process cases); each opens a
database in its own temporary directory, and a test build panics if one asks for the real state
directory.

## The freeze state file

`freeze` keeps the machines the operator froze with `f` in `$XDG_STATE_HOME/auspex/state.toml`
(else `~/.local/state/auspex/state.toml`; a relative `XDG_STATE_HOME` is ignored), **not** in
`config.toml`, which home-manager makes a read-only store symlink. The directory is 0700 and the
file 0600, owned by the user, with one name, never followed through a symlink.

```toml
version = 1

[fleets."/home/me/clan/fleet"]
frozen = ["luna", "sol"]
```

Keyed by the fleet flake's canonical path, so two fleets do not share freezes. Written by
changing **one machine** under an exclusive lock on the directory, then replacing the file with
a rename (temporary file 0600, flushed, renamed, directory flushed): a reader sees the old file
or the new one, two auspex processes do not lose each other's freezes, and keys this build does
not know are kept. A write can also carry the freezes an earlier save failed to keep (`set_with`), so the first write that works stores them too. The state is read again (`load`) at the `y` of an update and right before `clan` starts, so a freeze made by another running auspex is honoured. **Unknown is not empty:** a file that is not valid, or written by a newer
auspex (`version` above 1), is refused and never written over, and the caller must treat
freezes as unknown (the TUI then refuses `u` and `f` for every machine, and says why). A missing
file is the empty set.

## The action log

`deploylog` records everything auspex does to a machine (deploy, build, reboot, rollback,
freeze, unfreeze) in one SQLite database. **The weekly homelab digest reads that file
directly, so what follows is a stable, versioned contract**, like the `--json` output, and
`the_schema_is_pinned` (in `src/deploylog/tests.rs`) fails when the schema changes.

**Location.** `$XDG_STATE_HOME/auspex/log.sqlite`, else `~/.local/state/auspex/log.sqlite`
(a relative `XDG_STATE_HOME` is ignored). The directory is 0700 and owned by the user, the
file 0600 with no hard link besides its own; a symlink in place of either is refused. Never
inside the fleet repository (checked before any directory is created). The `-wal` and `-shm`
files auspex creates take the database's mode from SQLite; an existing one is not checked. The
file is in WAL mode: read it with a read-only connection (`file:…/log.sqlite?mode=ro`), never
write to it, and never `VACUUM` or change its journal mode.

**Local file systems only.** WAL keeps an index in shared memory, which does not work across
hosts: two machines writing one log over NFS can corrupt it. **On Linux** auspex refuses a
directory that `statfs` reports as NFS, SMB/CIFS, FUSE or 9p, before it creates anything. That
includes *local* FUSE (bindfs, gocryptfs, ntfs-3g, virtiofs): put the state directory on a
plain local file system (`XDG_STATE_HOME`). **On macOS** it refuses a directory whose `statfs`
type name (`f_fstypename`, what `mount` prints) is `nfs`, `smbfs`, `afpfs`, `webdav`, `macfuse` or
`osxfuse`. Do not share the file between machines. Since auspex closes the rows it finds
interrupted at startup (below), sharing it anyway can lose results, not only show them
wrongly: a host that looks the same (cloned VMs with one `/etc/machine-id` and host name, two
Macs with one host name) can take another's live writer for dead and close its row, and that
writer's own result is then refused.
On a read-only file system it opens read-only when SQLite can read it: history is shown,
`start` and `finish` fail. SQLite reads a WAL database only with its `-shm` index, which it
must find or create; where it cannot (a directory it cannot write, with no `-shm` in it), the
open fails and says so, rather than show history that may be stale or torn.

**Version.** `PRAGMA user_version` is the schema version, currently **1**. An empty file is
created at 1. auspex refuses (and does not touch) a file with a higher version, and a file with
tables but version 0. The rule for changes: a **new nullable column** is additive and keeps
version 1 (a reader must name the columns it wants, never `SELECT *` by position; auspex adds a
column a file lacks with `ALTER TABLE ... ADD COLUMN` under the write lock when it opens it.
Where it cannot (read-only, locked, or a hand-edited row that breaks a `CHECK`), the file is
still read, a missing column as NULL, and written where its columns suffice; the next write
tries again); **anything
else** (renaming, removing or retyping a column, changing a value set, a new `NOT NULL`
column) bumps the version, and ships with a migration that runs on open. Rows are never
deleted by auspex. **A migration bumps `user_version` in the same transaction that changes the
schema.** Every write auspex makes (`start`, `finish`, closing interrupted rows, the columns an
open adds) holds the write lock (`BEGIN IMMEDIATE`) and reads `user_version` first (an open
that finds it newer refuses the file as above): an older auspex that is still running
when a newer one migrates the file refuses to write ("a newer auspex upgraded the action log
…; restart auspex"), so no row of the old shape is added after a migration. It keeps reading
while the columns it reads exist, and says the same when a read fails on a newer file.

**Table `actions`**, one row per action:

| Column | Type | Meaning |
|---|---|---|
| `id` | integer, primary key | Row id; increases with time of insertion. |
| `kind` | text, not null | `deploy` (`clan machines update`), `build` (build only), `reboot`, `rollback`, `freeze`, `unfreeze` (written for every `f` that changes a freeze made at the keyboard; `detail` is `frozen`/`unfrozen`, or why the state file could not be written). A freeze declared in `config.toml` is not an action and has no row. |
| `machine` | text, not null | The machine's name from the inventory, sanitised (no control or format characters), at most 255 bytes. |
| `fleet_commit` | text | The fleet repository's commit when the action started: lowercase hex, 4 to 64 characters. NULL when unknown. |
| `fleet_dirty` | integer | 1 if the fleet tree had uncommitted changes, 0 if clean, NULL when unknown. |
| `started_at` | text, not null | UTC RFC 3339 with milliseconds, fixed width: `2026-11-18T09:30:00.123Z`. Text order is time order. |
| `ended_at` | text | Same form. NULL while running, and for a row nobody finished. |
| `result` | text | `succeeded`, `failed`, `cancelled`, `timed_out` or `interrupted` (the result was not recorded: see below). NULL while running or unfinished. NULL exactly when `ended_at` is. |
| `exit_code` | integer | The process's exit code, when there was one (never set before `ended_at`). |
| `who` | text, not null | The operator (`$USER`). It records, it does not authenticate. |
| `host` | text, not null | The host auspex ran on. |
| `detail` | text | A short summary of the outcome, sanitised line by line (control characters removed, empty lines dropped), at most 4096 bytes. **If it was longer, its end was kept** and it starts with `…`: the cause of a failure is last. **Never clan's output**: the caller passes a summary, because output can hold whatever a machine prints. |
| `auspex_version` | text, not null | The auspex that wrote the row, sanitised, at most 255 bytes. |
| `pid`, `pid_start`, `machine_id`, `pid_ns` | integer, text, text, text | The writing process, for auspex's own interrupted-row check: its pid (as `/proc` names it); `<boot id>/<start time>`; `/etc/machine-id` (the host name on macOS); the pid-namespace link (`pid:[<inode>]`). **Ignore them**: not part of the contract's meaning. |
| `system_path` | text or null | For a `deploy` that `clan` reported done: the system the machine said it ran at the next probe. Null when unknown (no probe answered, or a row of an older auspex). The same moment fills `fleet_commit` and `fleet_dirty` from the machine's `configurationRevision`, when it has one. |
| `closure_bytes` | integer or null | The size of that system's closure, only when it was already in this computer's store (`nix path-info`, after the deploy). Null when unknown. |

**An unfinished row.** `result IS NULL` means *running*, or *auspex died before it
finished*. auspex's own queries tell the two apart (a row whose writing process is gone is
reported `interrupted`) and write nothing back. At startup the TUI **writes that judgement
down**: each such row gets `result` `interrupted`, `detail` `interrupted (auspex exited)` and
`ended_at` **the time it was found** (not when auspex died, which nobody knows). So
`interrupted` means **the result was not recorded**, not always that the action was cut short:
a crash or kill, but also an action that ended while its `finish` could not be written (disk
full, the log busy past its deadline, the quit's grace running out, or a newer auspex having
upgraded the file). A row of a live auspex is never closed. Both judge only a row whose writer they can
see: same `host`, same `machine_id`, same `pid_ns`. A writer in a container (another pid
namespace) or on another machine that shares the host name stays *running* for ever, never
dead. SQL cannot look at processes, so **the digest reads a row with `result IS NULL` and
`started_at` more than 24 hours old as interrupted**, and a younger one as running.

**Indexes.** `actions_machine_started (machine, started_at DESC, id DESC)` answers "the last N
actions of machine M" without a sort; `actions_started (started_at, id)` answers "everything in
the last 7 days" with a range scan. The log gains a handful of rows a day; nothing else is
indexed.

**The digest's week**, for example (`the_readmes_digest_query_runs_and_counts_what_it_says`
runs it against a fixture):

```sql
SELECT machine,
       count(*)                                                       AS actions,
       coalesce(sum(kind = 'deploy' AND result = 'succeeded'), 0)     AS deploys_ok,
       coalesce(sum(result IN ('failed', 'timed_out')), 0)            AS failures,
       coalesce(sum(result = 'interrupted'
                    OR (result IS NULL
                        AND started_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-24 hours'))), 0)
                                                                      AS interrupted
FROM actions
WHERE started_at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-7 days')
GROUP BY machine
ORDER BY machine;
```

**Concurrency and failure.** Two auspex processes (the TUI and a `--json` run) may write at
once: WAL, a 5-second busy timeout, one short statement per transaction, all on tokio's
blocking pool. Every call has **one total deadline, 2 seconds by default, on its wait before the
statement**: for the shared connection and for another process's lock (the busy timeout is cut
to what the call has left), so a burst of calls (one per machine for `U`) waits 2 seconds in
all, not once per call. A call still waiting at its deadline fails with `Timeout` and has
written nothing. **A statement that has begun runs to completion** (one short `INSERT` or
`UPDATE`, not interrupted: interrupting it could not promise that a `Timeout` wrote nothing),
so a stalled disk stalls the call. A call whose future is dropped before it begins its
statement never begins it; one already in its statement completes atomically.

**The log must never hold up or decide a deploy.** Callers do not await a log call on a deploy's
critical path (start the deploy, and write the row beside it: this, not the deadline, is what
keeps a stalled disk from holding a deploy), and never turn a log error into
the action's result: a full disk, a locked file, a read-only file system or a timeout fail the
log call, and the deploy that ran still succeeded or failed on its own.
