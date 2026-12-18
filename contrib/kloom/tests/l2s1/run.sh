#!/usr/bin/env bash
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel)"
SRC="${ROOT}/contrib/kloom/src/l2s1.k"
DEF="${ROOT}/contrib/kloom/.build-l2s1"
TESTS="${ROOT}/contrib/kloom/tests/l2s1"

command -v kompile >/dev/null || { echo "kompile is required" >&2; exit 1; }
command -v krun >/dev/null || { echo "krun is required" >&2; exit 1; }
if [[ ! -f "${DEF}/definition.kore" || "${SRC}" -nt "${DEF}/timestamp" ]]; then
    kompile "${SRC}" --backend haskell -o "${DEF}"
    touch "${DEF}/timestamp"
fi

TMP="$(mktemp -d)"
trap 'rm -rf "${TMP}"' EXIT
: > "${TMP}/actual.txt"
for input in "${TESTS}"/*.l2s1; do
    name="$(basename "${input}" .l2s1)"
    output="${TMP}/${name}.out"
    krun "${input}" --definition "${DEF}" --output pretty > "${output}"
    kcell="$(awk '/<k>/{inside=1;next}/<\/k>/{inside=0}inside{gsub(/[[:space:]]/,"");printf "%s",$0}' "${output}")"
    [[ "${kcell}" == ".K" ]] || { echo "${name}: stuck K configuration" >&2; exit 1; }
    status="$(awk '/<status>/{getline;gsub(/[[:space:]]/,"");print;exit}' "${output}")"
    steps="$(awk '/<steps>/{getline;gsub(/[[:space:]]/,"");print;exit}' "${output}")"
    values="$(awk '/<values>/{getline;gsub(/^[[:space:]]*"|"[[:space:]]*$/,"");print;exit}' "${output}")"
    [[ -n "${status}" && -n "${steps}" && -n "${values}" ]] || {
        echo "${name}: incomplete K output" >&2
        exit 1
    }
    printf '%s %s %s %s\n' "${name}" "${status}" "${steps}" "${values}" >> "${TMP}/actual.txt"
done

diff -u "${TESTS}/expected.txt" "${TMP}/actual.txt"
