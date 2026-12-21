#!/bin/sh
# Only the CLI drives inference. This loop schedules SQL files and never sees logits or activations.
set -efu
cd "$(dirname "$0")/../.."
duckdb=${DUCKDB_CLI:-.tools/duckdb}
precision=${LOOM_MATVEC:-fp64}
case "$precision" in
    fp64|fp32|bf16) ;;
    *) echo "LOOM_MATVEC must be fp64, fp32 or bf16" >&2; exit 2 ;;
esac
if [ "$#" -eq 0 ]; then set -- --text 'The capital of France is'; fi
if [ "$1" = --text ] || [ "$1" = --chat ]; then
    mode=$1
    if [ "$#" -ne 2 ] || [ -z "$2" ] || [ "$(printf '%s' "$2" | wc -c)" -gt 256 ]; then
        echo "use --text or --chat with one prompt of 1 to 256 UTF-8 bytes" >&2
        exit 2
    fi
    # Pass only hex digits into SQL. Never evaluate the prompt as SQL or shell.
    hex=$(printf '%s' "$2" | od -An -v -tx1 | tr -d ' \n')
    ids=$("$duckdb" -batch -no-init -bail -list -noheader \
        -cmd "SET VARIABLE prompt_hex='$hex';" < scripts/qwen35/tokenize.sql)
    set -- $ids
    [ "$#" -gt 0 ] || exit 2
    if [ "$mode" = --chat ]; then
        # Single user turn, no system message, enable_thinking=false.
        # <|im_start|>user\n...<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n
        set -- 248045 846 198 "$@" 248046 198 248045 74455 198 248068 271 248069 271
    fi
fi
steps=${NEW_TOKENS:-2}
check_number() {
    case "$1" in ''|0?*|*[!0-9]*|???????*) echo "expected a nonnegative integer" >&2; exit 2;; esac
}
check_number "$steps"
NEW_LIMIT=$steps
for id do
    check_number "$id"
    [ "$id" -lt 248320 ] || exit 2
done
if [ "$steps" -lt 1 ] || [ "$((steps + $#))" -gt 64 ]; then
    echo "require at least one new token and at most 64 total tokens" >&2
    exit 2
fi
{
    echo "SET VARIABLE matvec_mode='$precision';"
    echo '.read scripts/qwen35/init.sql'
    echo "SELECT '$*' AS prompt_ids;"
    pos=0
    while [ "$steps" -gt 0 ]; do
        echo "SET VARIABLE pos=$pos;"
        if [ "$#" -gt 0 ]; then
            echo "SET VARIABLE token=$1;"
            shift
        else
            echo "SET VARIABLE token=(SELECT id FROM generated WHERE t=$pos);"
        fi
        echo "SET VARIABLE x=(SELECT head_(w,var_('token')%32,1024)::DOUBLE[] FROM embedding WHERE i=var_('token')//32);"
        l=0
        while [ "$l" -lt 24 ]; do
            echo "SET VARIABLE layer=$l;"
            echo "SET VARIABLE g=vector_('input_layernorm');"
            echo "SET VARIABLE xn=norm_(var_('x'),var_('g'));"
            if [ "$((l % 4))" -eq 3 ]; then
                echo '.read scripts/qwen35/full.sql'
            else
                echo '.read scripts/qwen35/linear.sql'
            fi
            echo '.read scripts/qwen35/ffn.sql'
            if [ "${LOOM_TRACE:-0}" = 1 ]; then
                echo "SELECT 'hidden' AS kind,$pos,$l,var_('x');"
            fi
            l=$((l+1))
        done
        if [ "$#" -eq 0 ]; then
            echo '.read scripts/qwen35/logits.sql'
            steps=$((steps-1))
        fi
        pos=$((pos+1))
    done
    echo "WITH stop_at AS (SELECT min(t) AS stop_pos FROM generated WHERE id IN (248044,248046)),
          output AS (SELECT unhex(coalesce(string_agg(hex(piece),'' ORDER BY t)
          FILTER (WHERE stop_pos IS NULL OR t<stop_pos),'')) AS bytes_,count(piece) AS n
          FROM generated LEFT JOIN vocab USING(id) CROSS JOIN stop_at)
          SELECT CASE WHEN n<>$NEW_LIMIT THEN error('unmapped output token')
                      ELSE coalesce(try(decode(bytes_)), 'partial UTF-8, hex='||hex(bytes_)) END AS completion
          FROM output;"
} | "$duckdb" -batch -no-init -unsigned -bail -list
