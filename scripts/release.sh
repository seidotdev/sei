#!/usr/bin/env bash
# One version for everything in this repository, and the packages that go to the public registries.
#   version 0.2.0    write it wherever it is named
#   check v0.2.0     fail unless this tag names the version of every package
#   crates           publish the crates that crates.io does not have in this version yet
set -euo pipefail
cd "$(dirname "$0")/.."
# Each needs only those before it.
crates=(sei-transcript-ir sei-plugin sei-crypto sei-types sei-client-core sei-os sei-link sei-client)
plain='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
version=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/sei-client/Cargo.toml)

fit() {
    [[ $1 =~ $plain ]] || { echo "name a version like 0.2.0, not '$1'" >&2; exit 1; }
    # An application with 0.1.0 also takes any later 0.1 of its parts, which need not fit it.
    [[ $1 != 0.1.* ]] || { echo "go on with 0.2.0: a 0.1 could break what uses 0.1.0" >&2; exit 1; }
}

case ${1-} in
version)
    fit "${2-}"
    OLD=$version NEW=$2 perl -pi -e 's/^version = "\Q$ENV{OLD}\E"/version = "$ENV{NEW}"/;
        s/(path = "[^"]*", version = "=?)\Q$ENV{OLD}\E"/$1$ENV{NEW}"/' crates/*/Cargo.toml vendor/*/Cargo.toml
    OLD=$version NEW=$2 perl -pi -e 's/"version": "\Q$ENV{OLD}\E"/"version": "$ENV{NEW}"/' sdk/web/package.json
    OLD=$version NEW=$2 perl -pi -e 's/(sdk|client)-\Q$ENV{OLD}\E\.t/$1-$ENV{NEW}.t/g' docs/sdk/quickstart.md
    cargo update --quiet --workspace
    "$0" check "v$2"
    ;;
check)
    tag=${2-}
    [[ $tag == v* ]] || { echo "a release is named like v0.2.0, not '$tag'" >&2; exit 1; }
    fit "${tag#v}"
    all=$(cargo metadata --locked --format-version 1 | jq -r '.packages[]
        | select(.source == null) | "\(.name) \(.version) \(if .publish == [] then "private" else "public" end)"')
    wrong=$(grep -v " ${tag#v} " <<< "$all" || true)
    web=$(jq -r .version sdk/web/package.json)
    [ "$web" = "${tag#v}" ] || wrong+=" @sei_dev/sdk $web"
    [ -z "$wrong" ] || { echo "these do not have the version of $tag:" "$wrong" >&2; exit 1; }
    public=$(awk '$3 == "public" { print $1 }' <<< "$all" | sort)
    [ "$public" = "$(printf '%s\n' "${crates[@]}" | sort)" ] || {
        echo "the crates to publish are not those listed in $0:" $public >&2
        exit 1
    }
    ;;
crates)
    for crate in "${crates[@]}"; do
        # Another try after one that stopped in the middle goes on where that ended.
        there=$(curl -sS --retry 3 -w '\n%{http_code}' "https://index.crates.io/se/i-/$crate")
        case ${there##*$'\n'} in
        200) ;;
        *) echo "crates.io does not say which versions of $crate it has" >&2; exit 1 ;;
        esac
        if jq -se --arg v "$version" 'any(.[]; .vers == $v)' <<< "${there%$'\n'*}" > /dev/null; then
            echo "$crate $version is there"
            continue
        fi
        manifest=crates/$crate/Cargo.toml
        [ -f "$manifest" ] || manifest=vendor/${crate#sei-}/Cargo.toml
        # What is published was built before, where no token was: no code of others runs here.
        cargo publish --locked --no-verify --manifest-path "$manifest"
    done
    ;;
*)
    sed -n '2,5s/^# *//p' "$0" >&2
    exit 1
    ;;
esac
