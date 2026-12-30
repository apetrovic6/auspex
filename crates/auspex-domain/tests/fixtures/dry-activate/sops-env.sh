#!/nix/store/q76h188d5hfmxkqxkavljz0vl482sq7p-bash-5.3p20/bin/bash


export PATH="$PATH"

source /nix/store/mhxn5kwnri3z9hdzi3x0980id65p0icn-lib.sh

systemConfig='/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nixos-system-sol-26.11'

export PATH=/empty
for i in /nix/store/cb987zkxvsv0490753ilrvn5yk7ylgxi-coreutils-9.12 /nix/store/c3f45pxlb81gzz4w1nym7lpznfypva7s-gnugrep-3.12 /nix/store/99v13ig4382mngi6ggf0csqi7rfa04j5-findutils-4.11.0 /nix/store/0vr3l0sxz3arj2jlk44wsp0f0m4b4yli-getent-glibc-2.44-57 /nix/store/j64r0mf0yy7pvcbavlqidfnpsdnrldj2-glibc-2.44-57-bin /nix/store/82qxn7mh0g7wdfg7a82ndpnsai03bk5y-shadow-4.20.3 /nix/store/2lgg8jqyzjp60svh7kmp39kqwnig31p2-util-linux-2.42.4-bin; do
    PATH=$PATH:$i/bin:$i/sbin
done

_status=0
trap "_status=1 _localstatus=\$?" ERR

# Ensure a consistent umask.
umask 0022

#### Activation script snippet stdio does not support dry activation.
#### Activation script snippet binsh does not support dry activation.
#### Activation script snippet specialfs does not support dry activation.
#### Activation script snippet setupSecretsForUsers:
_localstatus=0
[ -e /run/current-system ] || echo setting up secrets for users...
(
  export GNUPGHOME='/var/lib/gnupg'
  export HOME='/var/empty'
  export PATH=''
  /nix/store/h5806ip00421n3581f016d7pydvfcdfr-sops-install-secrets-0.0.1/bin/sops-install-secrets -ignore-passwd /nix/store/mra6vmfp14lmy7nwy46i8428kphq9z9i-manifest-for-users.json
)


if (( _localstatus > 0 )); then
  printf "Activation script snippet '%s' failed (%s)\n" "setupSecretsForUsers" "$_localstatus"
fi

#### Activation script snippet users:
_localstatus=0
install -m 0700 -d /root
install -m 0755 -d /home

/nix/store/isl7hjxa1690lj18rp37mwlpnb9rqgda-perl-5.42.3-env/bin/perl \
-w /nix/store/dyx8qsmgnsz2csfzwn723gbd2jvp0j7g-update-users-groups.pl /nix/store/fy776dafypwcrg2ksgnsmhh6lqdkx2nn-users-groups.json

if (( _localstatus > 0 )); then
  printf "Activation script snippet '%s' failed (%s)\n" "users" "$_localstatus"
fi

#### Activation script snippet groups does not support dry activation.
#### Activation script snippet etc does not support dry activation.
#### Activation script snippet hashes does not support dry activation.
#### Activation script snippet modprobe does not support dry activation.
#### Activation script snippet setupSecrets:
_localstatus=0
[ -e /run/current-system ] || echo setting up secrets...
(
  export GNUPGHOME='/var/lib/gnupg'
  export HOME='/var/empty'
  export PATH=''
  /nix/store/h5806ip00421n3581f016d7pydvfcdfr-sops-install-secrets-0.0.1/bin/sops-install-secrets /nix/store/cjcywk0z2y4s5mmipn2k8rk5fblbirma-manifest.json
)


if (( _localstatus > 0 )); then
  printf "Activation script snippet '%s' failed (%s)\n" "setupSecrets" "$_localstatus"
fi

#### Activation script snippet udevd does not support dry activation.
#### Activation script snippet usrbinenv does not support dry activation.
#### Activation script snippet var does not support dry activation.
