#!/usr/bin/env bash
# Compara o desempenho do commit atual com uma base (padrao: origin/main), na
# mesma maquina: num runner compartilhado um numero fixo da alarme falso, a
# diferenca entre os dois no mesmo lugar nao.
#
#   scripts/bench-compare.sh [base] [limite_em_%]
#
# Roda o bench_pipeline (src/server.rs) N vezes de cada lado, intercalado, e
# compara a mediana de:
#   feed    MB/s que o terminal consome (maior e melhor)
#   stream  us por frame com 1 janela e saida jorrando (menor e melhor)
# Sai com 1 se algum piorar mais que o limite (padrao 10%).
set -euo pipefail

base=${1:-origin/main}
limit=${2:-10}
runs=${RUNS:-5}
root=$(git rev-parse --show-toplevel)
wt=$(mktemp -d)
trap 'git -C "$root" worktree remove --force "$wt" >/dev/null 2>&1 || true; rm -rf "$wt"' EXIT

git -C "$root" worktree add -q --detach "$wt" "$base"
echo "base: $(git -C "$wt" log --oneline -1)"
echo "novo: $(git -C "$root" log --oneline -1)"

bench() { # dir target_dir
    (cd "$1" && CARGO_TARGET_DIR="$2" cargo test -q --locked --profile quick --lib bench_pipeline -- --ignored --nocapture 2>/dev/null)
}
# Compila antes, fora da medicao.
bench "$wt" "$root/target/bench-base" >/dev/null
bench "$root" "$root/target" >/dev/null

declare -a bf bs nf ns
for i in $(seq "$runs"); do
    out=$(bench "$wt" "$root/target/bench-base")
    bf+=("$(sed -n 's/^feed: \([0-9.]*\) MB.*/\1/p' <<<"$out")")
    bs+=("$(sed -n 's/^stream 1 cliente(s): \([0-9.]*\) us.*/\1/p' <<<"$out")")
    out=$(bench "$root" "$root/target")
    nf+=("$(sed -n 's/^feed: \([0-9.]*\) MB.*/\1/p' <<<"$out")")
    ns+=("$(sed -n 's/^stream 1 cliente(s): \([0-9.]*\) us.*/\1/p' <<<"$out")")
done

median() { printf '%s\n' "$@" | sort -g | awk '{v[NR]=$1} END {print (NR%2) ? v[(NR+1)/2] : (v[NR/2]+v[NR/2+1])/2}'; }
mbf=$(median "${bf[@]}"); mnf=$(median "${nf[@]}")
mbs=$(median "${bs[@]}"); mns=$(median "${ns[@]}")

awk -v bf="$mbf" -v nf="$mnf" -v bs="$mbs" -v ns="$mns" -v lim="$limit" -v runs="$runs" 'BEGIN {
    df = (nf - bf) / bf * 100
    ds = (ns - bs) / bs * 100
    printf "mediana de %d rodadas      base       novo     diferenca\n", runs
    printf "feed   (MB/s, maior melhor) %8.1f  %8.1f  %+7.1f%%\n", bf, nf, df
    printf "stream (us/frame, menor)    %8.1f  %8.1f  %+7.1f%%\n", bs, ns, ds
    bad = 0
    if (df < -lim) { printf "PIOROU: feed caiu mais de %d%%\n", lim; bad = 1 }
    if (ds > lim)  { printf "PIOROU: frame ficou mais de %d%% mais lento\n", lim; bad = 1 }
    if (!bad) print "ok: dentro do limite de " lim "%"
    exit bad
}'
