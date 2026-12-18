<#
  Instala ou atualiza o Duck a partir do ultimo release, sem compilar nada.
  Installs or updates Duck from the latest release, nothing to build.

    irm https://raw.githubusercontent.com/herlondf/duck/main/get.ps1 | iex
    & ([scriptblock]::Create((irm .../get.ps1))) -Boot -ClaudeHooks    (opcoes do install.ps1)
    & ([scriptblock]::Create((irm .../get.ps1))) -Yes                  (sem perguntas: o padrao do checklist)
    $env:DUCK_VERSION = 'v0.1.0'; irm .../get.ps1 | iex               (uma versao especifica)

  Na primeira instalacao o install.ps1 mostra um checklist (hooks e statusline
  do Claude Code, ~/.duck.lua, menu Iniciar, logon, atualizacoes automaticas,
  extensoes): numeros ligam/desligam, Enter confirma.

  Fica em %LOCALAPPDATA%\Duck (binarios em %LOCALAPPDATA%\Duck\bin, no PATH do usuario).
  Roda no Windows PowerShell 5.1 ou no PowerShell 7; o instalador precisa do 7 (pwsh).
#>
param([Parameter(ValueFromRemainingArguments = $true)] [string[]] $Rest)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$repo = if ($env:DUCK_REPO) { $env:DUCK_REPO } else { 'herlondf/duck' }
$base = if ($env:DUCK_VERSION) { "https://github.com/$repo/releases/download/$($env:DUCK_VERSION)" } else { "https://github.com/$repo/releases/latest/download" }
$name = 'duck-windows-x86_64.zip'

$pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
if (-not $pwsh) { throw 'PowerShell 7 nao encontrado / not found: winget install Microsoft.PowerShell (depois rode de novo / then run again)' }

$tmp = Join-Path $env:TEMP "duck-get-$PID"
New-Item -ItemType Directory -Force $tmp | Out-Null
try {
  Write-Host "Baixando / downloading $base/$name"
  Invoke-WebRequest "$base/$name" -OutFile "$tmp\$name" -UseBasicParsing
  Invoke-WebRequest "$base/SHA256SUMS" -OutFile "$tmp\SHA256SUMS" -UseBasicParsing
  $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match "\s\*?$([regex]::Escape($name))$" } | Select-Object -First 1
  $want = if ($line) { ($line -split '\s+')[0] } else { '' }
  $got = (Get-FileHash "$tmp\$name" -Algorithm SHA256).Hash
  if (-not $want -or $want -ne $got) { throw "Checksum nao confere / checksum mismatch: $name" }
  # Assinatura do SHA256SUMS pela chave dos releases (desde a 0.7.1), com o
  # ssh-keygen do OpenSSH do Windows. O ultimo release tem que estar assinado.
  $key = 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINL22VdjoTwIg519rlJ8hvTnQl0Ur1CcQazM07RtLriq'
  $sig = "$tmp\SHA256SUMS.sig"
  $hasSig = $true
  try { Invoke-WebRequest "$base/SHA256SUMS.sig" -OutFile $sig -UseBasicParsing } catch { $hasSig = $false }
  if ($hasSig) {
    $kg = Get-Command ssh-keygen -ErrorAction SilentlyContinue
    if ($kg) {
      Set-Content "$tmp\allowed" "duck-release namespaces=`"duck-release`" $key" -Encoding ascii
      # Arquivo direto na entrada (o pipe do PowerShell muda bytes e quebra de linha).
      $p = Start-Process $kg.Source -ArgumentList @('-Y', 'verify', '-f', "`"$tmp\allowed`"", '-I', 'duck-release', '-n', 'duck-release', '-s', "`"$sig`"") `
        -RedirectStandardInput "$tmp\SHA256SUMS" -RedirectStandardOutput "$tmp\verify.out" -RedirectStandardError "$tmp\verify.err" -NoNewWindow -Wait -PassThru
      if ($p.ExitCode) { throw 'Assinatura do release nao confere / release signature mismatch' }
      Write-Host 'Assinatura conferida / signature verified'
    } else { Write-Warning 'Sem ssh-keygen: so o checksum foi conferido / no ssh-keygen: checksum only' }
  } elseif (-not $env:DUCK_VERSION) { throw "Release sem assinatura / unsigned release: $base" }
  else { Write-Warning "$($env:DUCK_VERSION) nao tem assinatura (anterior a 0.7.1) / unsigned (before 0.7.1)" }

  $dest = Join-Path $env:LOCALAPPDATA 'Duck'
  # Extensoes antigas saem (arquivos apagados numa versao nova nao ficam para tras).
  if (Test-Path "$dest\extensions") { Remove-Item "$dest\extensions" -Recurse -Force -ErrorAction SilentlyContinue }
  Expand-Archive "$tmp\$name" -DestinationPath $dest -Force
  & $pwsh.Source -NoProfile -File "$dest\install.ps1" @Rest
  if ($LASTEXITCODE) { throw "install.ps1 falhou / failed ($LASTEXITCODE)" }
} finally {
  Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
