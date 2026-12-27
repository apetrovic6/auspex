# Local S3: devenv's RustFS service under `devenv up`, with its buckets already there.
#
# One concern per file (see devenv.nix). This one owns the object store process, the bucket
# set a developer starts with, and the endpoint and credentials a client of it uses.
#
# RustFS rather than MinIO because nixpkgs dropped MinIO ("abandoned upstream"), and RustFS is
# the S3 server nixpkgs packages and the cache serves: `pkgs.rustfs`, 1.0.3 in the pinned
# devenv-nixpkgs. devenv's own `services.rustfs` module runs it from that package, so it moves
# with the pin, like otelcol in nix/observability.nix, and needs no input of its own. (The
# template used to carry a `rustfs` flake input that nothing read, the module included.)
#
# The module, rather than a process of our own, for what it already gets right: 127.0.0.1,
# port allocation (`services.rustfs.port` and `consolePort` are where the search starts, so a
# second stack on the machine moves up instead of sharing this one's store) and its data
# directory under $DEVENV_STATE. What it costs: it exports `RUSTFS_*` into the plain shell,
# keys included, which is fine for the committed development keys below, and it puts rustfs
# on PATH.
#
# What it lacks is buckets, so this file forces two of the module's settings, and a devenv
# bump must re-read src/modules/services/rustfs.nix against them, then run `just s3-smoke`
# (starts rustfs alone, checks the buckets, stops it):
# - `exec`: the module's own command, run under a wrapper that creates the buckets once the
#   server answers, then stays on the server. Creating them inside the process, not in a task
#   ordered between it and the services, is what makes them exist whenever rustfs runs: in a
#   product with no services, under `devenv up rustfs`, and after `devenv processes restart
#   rustfs`, which is also how to re-create one. A failure exits the process, so `devenv
#   processes list` shows rustfs failed and `devenv processes logs rustfs` says why. It
#   also refuses ports another server already holds (see the wrapper).
# - `ready`: the module probes /health, which answers before the buckets exist. Ready here
#   means the wrapper finished them.
# Every service process waits for that (its `after`, in nix/services.nix beside the process
# it orders), so a service started by `devenv up` never sees a missing bucket, and a broken
# store keeps it from starting with the reason in rustfs's log.
#
# Behind `toolset.processes` (nix/profiles.nix), with the other `devenv up` processes: devenv
# realises a process's closure at shell entry, and RustFS's is ~690 MiB a CI shell that starts
# nothing has no use for.
{
  pkgs,
  lib,
  config,
  ...
}:
let
  cfg = config.objectStorage;
  rustfs = config.services.rustfs;

  # Where the module binds, for the endpoint and the taken-port check. Its `bind` is
  # `nullOr str`, but the module puts it in RUSTFS_ADDRESS as `${bind}:${port}`, so `null`
  # fails evaluation there ("cannot coerce null to a string", rustfs.nix). IPv6 is refused
  # too: a bare address comes out unbracketed (`::1:9000`), which RustFS 1.0.3 refuses at
  # start ("Invalid port format"); a bracketed one (`[::1]`) starts and serves, but bash's
  # /dev/tcp can't probe `[::1]` ("Name or service not known"), so the taken-port check
  # below would pass silently and a second RustFS could bind beside ours. So this is always
  # an IPv4 address or a host name.
  host = rustfs.bind;
  # The ports devenv allocated, which are the ones the server binds; the base ports while the
  # processes are off (a CI shell), where there is no server to point at anyway.
  apiPort = if rustfs.enable then config.processes.rustfs.ports.api.value else rustfs.port;
  consolePort =
    if rustfs.enable then config.processes.rustfs.ports.console.value else rustfs.consolePort;

  # The environment the server starts with: devenv's `env` (the module's RUSTFS_* merged with
  # `extraEnvironment`, and anything a product forces there) under the process's own `env`,
  # which wins at run time (measured: a `processes.rustfs.env.RUSTFS_SECRET_KEY` is the key
  # the server checks). The wrapper inherits the same, so it signs with these keys; the
  # options below read them here, so a client signs with them too.
  serverEnv = config.env // (config.processes.rustfs.env or { });

  # Written once every bucket exists, outside the data directory; the readiness probe. Removed
  # by a task before the process starts and by the wrapper on exit, so a marker left by a
  # killed run never reads as ready.
  readyMarker = "${config.devenv.state}/rustfs/buckets-ready";

  # The names known to fail against RustFS 1.0.3, checked at evaluation so a bad one fails
  # with the option's name instead of as a failed rustfs process. Probed on a scratch server
  # (a signed HEAD on an empty server, then a PUT, for each of 97 names):
  # - its 400 InvalidBucketName: 3 to 63 of a-z 0-9 . -, a letter or digit at each end, no
  #   `..`, `.-` or `-.`, not four dot-separated numbers (any four: `999.1.1.1` and
  #   `01.2.3.4` are refused like an IPv4 address), no `xn--` prefix;
  # - names its own routes answer for: `rustfs` (its admin prefix, 400) and `favicon.ico`
  #   (501) can't be created, and `health` can be, but HEAD /health is the health check and
  #   answers 200 on an empty server, so it would read as existing before it does.
  # Plus the prefixes and suffixes AWS reserves, which RustFS takes, so a name that works here
  # works against S3 too. This list is what the probe found, not RustFS's rules: the wrapper
  # also checks every bucket against ListBuckets before rustfs counts as ready, which catches
  # a route a later RustFS adds.
  reservedBuckets = [
    "health"
    "rustfs"
    "favicon.ico"
  ];
  validBucket =
    name:
    builtins.match "[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]" name != null
    && !(lib.any (s: lib.hasInfix s name) [
      ".."
      ".-"
      "-."
    ])
    && builtins.match "[0-9]+\\.[0-9]+\\.[0-9]+\\.[0-9]+" name == null
    && !(lib.elem name reservedBuckets)
    && !(lib.any (p: lib.hasPrefix p name) [
      "xn--"
      "sthree-"
      "amzn-s3-demo-"
    ])
    && !(lib.any (s: lib.hasSuffix s name) [
      "-s3alias"
      "--ol-s3"
      ".mrap"
      "--x-s3"
      "--table-s3"
    ]);
  bucketName = lib.types.addCheck lib.types.str validBucket // {
    description =
      "S3 bucket name (3-63 of a-z 0-9 . -, a letter or digit at each end, no `..`/`.-`/`-.`, "
      + "not four dot-separated numbers, not ${
        lib.concatMapStringsSep "/" (n: "`${n}`") reservedBuckets
      }, "
      + "no reserved `xn--`/`sthree-`/`amzn-s3-demo-` prefix "
      + "or `-s3alias`/`--ol-s3`/`.mrap`/`--x-s3`/`--table-s3` suffix)";
  };

  curl = "${lib.getExe pkgs.curl} --max-time 10";
  # Per attempt. devenv restarts a failed process 5 times (`restart.max`) and `devenv up -d`
  # stops waiting after 120 s, leaving its daemon behind; 6 attempts of 60 s measured exactly
  # that. 6 x 15 s (plus about 2 s each to start) ends `gave_up` inside the 120 s. RustFS
  # answers in about a second from a cold start.
  readyTimeout = 15;

  # The address and ports the server is given must be the ones the endpoint names, because the
  # endpoint is fixed at evaluation and the wrapper polls it. Compared on the merged values
  # (serverEnv, with `extraEnvironment`, `env` overrides and `processes.rustfs.env` applied),
  # not on what the module builds, which would always match.
  expectedAddress = {
    RUSTFS_ADDRESS = "${host}:${toString apiPort}";
    RUSTFS_PORT = toString apiPort;
    RUSTFS_CONSOLE_ADDRESS = "${host}:${toString consolePort}";
    RUSTFS_CONSOLE_PORT = toString consolePort;
  };
  addressOverrides = lib.filter (
    name: toString (serverEnv.${name} or "") != expectedAddress.${name}
  ) (lib.attrNames expectedAddress);

  # Runs as the rustfs process. The server is the module's command, configured by the
  # RUSTFS_* environment the module sets; the data directory comes from its setup task.
  # No `set -e`: every step that can fail is checked, so it fails through `fail` with a reason.
  wrapper = ''
    set -uo pipefail
    rm -f "${readyMarker}"
    server=
    fail() {
      echo "object-storage: $*" >&2
      if [ -n "$server" ]; then kill -TERM "$server" 2>/dev/null; wait "$server"; fi
      exit 1
    }
    trap 'rm -f "${readyMarker}"' EXIT

    # RustFS binds with SO_REUSEPORT, so a second server on a taken port starts anyway and the
    # kernel splits requests between the two stores. devenv allocates ports at evaluation, and
    # `devenv processes start`/`restart` reuse them, so a stack started since can hold them.
    # A server that binds between this check and ours is not caught; that window is the
    # few milliseconds until rustfs binds.
    for port in ${toString apiPort} ${toString consolePort}; do
      if (exec 3<>"/dev/tcp/${host}/$port") 2>/dev/null; then
        fail "${host}:$port is already taken (another stack?); run \`devenv processes down\`, then \`devenv up\`, to allocate free ports"
      fi
    done

    ${rustfs.package}/bin/rustfs "$RUSTFS_DATA_DIR" &
    server=$!
    trap 'kill -TERM "$server" 2>/dev/null; wait "$server"; exit' TERM INT

    # RustFS answers in about a second from a cold start. The deadline turns a server that
    # never answers where the endpoint says (anything the address assertion below misses)
    # into a failure with the URL in the log, instead of a wait with no end and no output.
    ready_url="${cfg.endpoint}/health/ready"
    deadline=$((SECONDS + ${toString readyTimeout}))
    until ${curl} -sf -o /dev/null "$ready_url"; do
      kill -0 "$server" 2>/dev/null || fail "rustfs exited before it was ready"
      [ "$SECONDS" -lt "$deadline" ] || fail "rustfs not ready after ${toString readyTimeout} s at $ready_url"
      sleep 0.2
    done

    # Signed with the keys the server was started with, which is what the module exported.
    sign=(--aws-sigv4 "aws:amz:${cfg.region}:s3" --user "$RUSTFS_ACCESS_KEY:$RUSTFS_SECRET_KEY")
    body=$(mktemp) || fail "mktemp failed"
    for bucket in ${lib.escapeShellArgs cfg.buckets}; do
      url="${cfg.endpoint}/$bucket"
      status=$(${curl} -s -o /dev/null -w '%{http_code}' -I "''${sign[@]}" "$url")
      case "$status" in
        200) echo "object-storage: bucket $bucket exists" ;;
        404)
          status=$(${curl} -s -o "$body" -w '%{http_code}' -X PUT "''${sign[@]}" "$url")
          [ "$status" = 200 ] || fail "creating bucket $bucket: HTTP $status: $(cat "$body")"
          echo "object-storage: bucket $bucket created"
          ;;
        # HEAD carries no body, so a GET says why (SignatureDoesNotMatch, AccessDenied, ...).
        # 000 is curl's own: no answer within --max-time, or the connection failed.
        *)
          ${curl} -s -o "$body" "''${sign[@]}" "$url?max-keys=0"
          fail "checking bucket $bucket: HTTP $status: $(cat "$body")"
          ;;
      esac
    done

    # A 200 from HEAD means something answered for that path, not that a bucket is stored
    # there (HEAD /health is the health check). ListBuckets is the store's own answer, so
    # every configured bucket must be in it before rustfs counts as ready.
    listing=$(${curl} -s -o "$body" -w '%{http_code}' "''${sign[@]}" "${cfg.endpoint}/")
    [ "$listing" = 200 ] || fail "listing buckets: HTTP $listing: $(cat "$body")"
    listed=$(<"$body")
    missing=
    for bucket in ${lib.escapeShellArgs cfg.buckets}; do
      [[ $listed == *"<Name>$bucket</Name>"* ]] || missing="$missing $bucket"
    done
    [ -z "$missing" ] || fail "missing from ListBuckets:$missing (the server answered for that path without a bucket there)"
    rm -f "$body"

    touch "${readyMarker}" || fail "cannot write ${readyMarker}"
    wait "$server"
  '';
in
{
  options.objectStorage = {
    buckets = lib.mkOption {
      type = lib.types.listOf bucketName;
      # The default applies only while nothing defines the option, so a product that sets its
      # own list (in devenv.nix or devenv.local.nix) replaces this one rather than adding to it.
      default = [ "dev" ];
      description = "Buckets rustfs creates every time it starts, before it counts as ready.";
    };

    # Read-only, like `observability.endpoint`: the one place a client (a service process's
    # env, a test, a script) reads where the store is and how to sign for it. Ports and keys
    # are set on `services.rustfs`.
    endpoint = lib.mkOption {
      type = lib.types.str;
      default = "http://${host}:${toString apiPort}";
      readOnly = true;
      description = "S3 endpoint URL, on the port devenv allocated.";
    };
    region = lib.mkOption {
      type = lib.types.str;
      default = "us-east-1";
      readOnly = true;
      description = "Region clients sign for; RustFS's default.";
    };
    accessKey = lib.mkOption {
      type = lib.types.str;
      default = serverEnv.RUSTFS_ACCESS_KEY or rustfs.accessKey;
      readOnly = true;
      description = "S3 access key the local server starts with: `services.rustfs.accessKey`, unless `extraEnvironment`, `env` or `processes.rustfs.env` sets RUSTFS_ACCESS_KEY. It is read from `env`, so use it in values, not in conditions that shape `env` (that recurses).";
    };
    secretKey = lib.mkOption {
      type = lib.types.str;
      default = serverEnv.RUSTFS_SECRET_KEY or rustfs.secretKey;
      readOnly = true;
      description = "S3 secret key the local server starts with: `services.rustfs.secretKey`, unless `extraEnvironment`, `env` or `processes.rustfs.env` sets RUSTFS_SECRET_KEY. It is read from `env`, so use it in values, not in conditions that shape `env` (that recurses).";
    };
  };

  config = lib.mkMerge [
    # Development credentials stay RustFS's defaults (`rustfsadmin`), committed on purpose like
    # postgres's role passwords in nix/services.nix: the server binds to 127.0.0.1 and holds
    # nothing but local test data, and its documentation and console login work unchanged.
    { services.rustfs.enable = config.toolset.processes; }

    (lib.mkIf rustfs.enable {
      assertions = [
        {
          assertion = rustfs.bind != null && !(lib.hasInfix ":" rustfs.bind);
          message = ''
            services.rustfs.bind must be an IPv4 address or a host name, not ${builtins.toJSON rustfs.bind}.
            null does not evaluate: devenv's rustfs module writes RUSTFS_ADDRESS as `<bind>:<port>`.
            IPv6 is refused: a bare address comes out unbracketed, which RustFS refuses ("Invalid port
            format"), and a bracketed one would start, but the wrapper's taken-port check can't probe it.'';
        }
        {
          # Skipped while bind is null: the first assertion reports that, and host is unusable.
          assertion = rustfs.bind == null || addressOverrides == [ ];
          message = ''
            ${lib.concatStringsSep ", " addressOverrides} must not be overridden for rustfs (via
            services.rustfs.extraEnvironment, env or processes.rustfs.env): objectStorage.endpoint and
            the wrapper's readiness check use ${expectedAddress.RUSTFS_ADDRESS}. Set services.rustfs.bind,
            port and consolePort instead.'';
        }
      ];
      processes.rustfs.exec = lib.mkForce wrapper;
      processes.rustfs.ready = {
        http.get = lib.mkForce null;
        exec = "test -e ${lib.escapeShellArg readyMarker}";
        period = 1;
      };
      # The wrapper removes the marker too, but only once bash is running; until then a marker
      # a SIGKILLed run left behind would pass the probe.
      tasks."object-storage:reset-ready" = {
        exec = "rm -f ${lib.escapeShellArg readyMarker}";
        before = [ "devenv:processes:rustfs" ];
      };
    })
  ];
}
