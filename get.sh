#!/bin/sh
# Instala ou atualiza o Duck a partir do ultimo release, sem compilar nada.
# Installs or updates Duck from the latest release, nothing to build.
#
#   curl -fsSL https://raw.githubusercontent.com/herlondf/duck/main/get.sh | sh
#   curl -fsSL .../get.sh | sh -s -- --boot --claude-hooks     (opcoes do install.sh)
#   curl -fsSL .../get.sh | sh -s -- --yes                     (sem perguntas: o padrao do checklist)
#   DUCK_VERSION=v0.1.0 sh get.sh                              (uma versao especifica)
#
# Na primeira instalacao o install.sh mostra um checklist (hooks e statusline
# do Claude Code, shell integration, ~/.duck.lua, menu, login, atualizacoes
# automaticas, extensoes); no `curl | sh` ele le as respostas do /dev/tty.
# First install shows a checklist; under `curl | sh` answers come from /dev/tty.
set -eu

repo="${DUCK_REPO:-herlondf/duck}"
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64|Linux-amd64) name=duck-linux-x86_64 ;;
  Linux-aarch64|Linux-arm64) name=duck-linux-arm64 ;;
  Darwin-arm64) name=duck-macos-arm64 ;;
  *)
    echo "Ainda nao ha pacote pronto para $(uname -s) $(uname -m). Compile do codigo: https://github.com/$repo#install" >&2
    echo "No prebuilt package for $(uname -s) $(uname -m) yet. Build from source: https://github.com/$repo#install" >&2
    exit 1 ;;
esac
if [ -n "${DUCK_VERSION:-}" ]; then base="https://github.com/$repo/releases/download/$DUCK_VERSION"
else base="https://github.com/$repo/releases/latest/download"; fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM
echo "Baixando / downloading $base/$name.tar.gz"
curl -fsSL -o "$tmp/$name.tar.gz" "$base/$name.tar.gz"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"
# sha256sum no Linux; no macOS o shasum (perl) e o que sempre existe.
if command -v sha256sum >/dev/null 2>&1; then sum="sha256sum"; else sum="shasum -a 256"; fi
(cd "$tmp" && grep "  $name.tar.gz\$" SHA256SUMS | $sum -c - >/dev/null) || {
  echo "Checksum nao confere / checksum mismatch: $name.tar.gz" >&2; exit 1; }
# Assinatura do SHA256SUMS pela chave dos releases (desde a 0.7.1). O ultimo
# release tem que estar assinado; uma versao antiga pedida em DUCK_VERSION pode
# nao ter, e so avisa.
key='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINL22VdjoTwIg519rlJ8hvTnQl0Ur1CcQazM07RtLriq'
if curl -fsSL -o "$tmp/SHA256SUMS.sig" "$base/SHA256SUMS.sig" 2>/dev/null; then
  if command -v ssh-keygen >/dev/null 2>&1; then
    printf 'duck-release namespaces="duck-release" %s\n' "$key" > "$tmp/allowed"
    ssh-keygen -Y verify -f "$tmp/allowed" -I duck-release -n duck-release -s "$tmp/SHA256SUMS.sig" < "$tmp/SHA256SUMS" >/dev/null 2>&1 || {
      echo "Assinatura do release nao confere / release signature mismatch" >&2; exit 1; }
    echo "Assinatura conferida / signature verified"
  else
    echo "Aviso: sem ssh-keygen, so o checksum foi conferido / warning: no ssh-keygen, checksum only" >&2
  fi
elif [ -z "${DUCK_VERSION:-}" ]; then
  echo "Release sem assinatura / unsigned release: $base" >&2; exit 1
else
  echo "Aviso: $DUCK_VERSION nao tem assinatura (anterior a 0.7.1) / warning: unsigned (before 0.7.1)" >&2
fi
tar xzf "$tmp/$name.tar.gz" -C "$tmp"
bash "$tmp/$name/install.sh" "$@"
