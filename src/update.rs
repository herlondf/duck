//! Atualizador: `duck update` e o aviso de versao nova na janela.
//!
//! So se atualiza sozinha a instalacao feita pelo release (get.sh / get.ps1).
//! A instalacao pelo codigo (clone + install) so muda quando pedem:
//! `duck update --release` passa a ser instalacao do release (no Linux o
//! get.sh poe os binarios no mesmo ~/.local/bin e grava install-kind, entao
//! dai em diante o `duck update` normal funciona) e `duck update --source`
//! faz git pull + ./install.sh no clone (precisa do cargo).
//! Quem instalou grava o tipo em <data_dir>/install-kind.
//! A troca dos binarios: no Linux/macOS e o get.sh da versao nova; no
//! Windows e feita aqui mesmo, sem PowerShell (ver `install_platform`).

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// owner/repo, do `repository` do Cargo.toml.
pub fn repo() -> &'static str {
    env!("CARGO_PKG_REPOSITORY").trim_end_matches('/').trim_start_matches("https://github.com/")
}

pub fn current() -> &'static str { env!("CARGO_PKG_VERSION") }

#[derive(Debug, PartialEq)]
pub enum Kind {
    Release,
    /// Pelo codigo: a pasta do clone ("" quando nao da para saber).
    Source(String),
}

fn kind_file() -> PathBuf { crate::proto::data_dir().join("install-kind") }

/// Tipo da instalacao. Sem o arquivo (instalado antes dele existir), pela
/// pasta: no Windows o release fica em <raiz>\bin com install.ps1 e sem
/// Cargo.toml na raiz; um clone tem Cargo.toml. No resto, pelo codigo, com
/// o clone achado por `find_clone` (ou "" se nao achar).
pub fn kind() -> Kind {
    let file = std::fs::read_to_string(kind_file()).ok();
    kind_from(file.as_deref(), crate::proto::current_exe().ok().as_deref(), &crate::proto::data_dir())
}

fn kind_from(file: Option<&str>, exe: Option<&Path>, data: &Path) -> Kind {
    if let Some(s) = file {
        let s = s.trim();
        if s == "release" { return Kind::Release; }
        // "source" sem pasta (arquivo velho ou mexido): procura o clone abaixo.
        if let Some(root) = s.strip_prefix("source").map(str::trim).filter(|r| !r.is_empty()) { return Kind::Source(root.to_string()); }
    }
    let root = exe.and_then(|e| e.parent()?.parent());
    match root {
        Some(r) if r.join("Cargo.toml").is_file() => Kind::Source(r.display().to_string()),
        Some(r) if cfg!(windows) && r.join("install.ps1").is_file() => Kind::Release,
        _ => Kind::Source(find_clone(exe, data).map(|p| p.display().to_string()).unwrap_or_default()),
    }
}

/// Um clone do Duck: Cargo.toml do pacote "duck" e o instalador ao lado.
fn is_clone(dir: &Path) -> bool {
    dir.join(if cfg!(windows) { "install.ps1" } else { "install.sh" }).is_file()
        && std::fs::read_to_string(dir.join("Cargo.toml")).is_ok_and(|t| t.lines().any(|l| l.replace(' ', "") == "name=\"duck\""))
}

/// O clone de uma instalacao pelo codigo sem install-kind. Pistas: o binario
/// rodando de dentro do clone (<clone>/target/release/duck) e o link
/// <data_dir>/extensions -> <clone>/extensions do `install.sh --extensions`.
/// A copia em ~/.local/bin nao diz de onde veio: ai None.
fn find_clone(exe: Option<&Path>, data: &Path) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = exe.map(|e| e.ancestors().skip(3).take(1).map(Path::to_path_buf).collect()).unwrap_or_default();
    if let Ok(t) = std::fs::read_link(data.join("extensions")) {
        let t = if t.is_absolute() { t } else { data.join(t) };
        cands.extend(t.parent().map(Path::to_path_buf));
    }
    cands.into_iter().find(|c| is_clone(c))
}

/// "0.1.10" > "0.1.9" (numerico, parte a parte; "v" na frente e ignorado).
pub fn newer(latest: &str, cur: &str) -> bool {
    let parts = |v: &str| v.trim().trim_start_matches('v').split(['.', '-']).map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (a, b) = (parts(latest), parts(cur));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y { return x > y; }
    }
    false
}

fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: a janela do Duck nao pisca um console
    }
    cmd
}

/// Ultima versao publicada ("0.1.4"), pela API do GitHub (curl vem no Linux,
/// no macOS e no Windows 10+).
pub fn latest() -> Result<String, String> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let out = quiet(std::process::Command::new(curl).args(["-fsSL", "--max-time", "15", "-H", "Accept: application/vnd.github+json", "-H", "User-Agent: duck-update", &url]))
        .stdin(std::process::Stdio::null()).output().map_err(|e| format!("curl: {e}"))?;
    if out.status.success() {
        let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
        if let Some(t) = v["tag_name"].as_str() { return Ok(t.trim_start_matches('v').to_string()); }
    }
    // A API sem token tem limite de 60 consultas por hora por IP (403 quando estoura, e outra ferramenta da
    // maquina pode ter gasto). A pagina /releases/latest do site redireciona para a tag e nao tem esse limite.
    let page = format!("https://github.com/{}/releases/latest", repo());
    let head = quiet(std::process::Command::new(curl).args(["-sI", "--max-time", "15", "-A", "duck-update", &page]))
        .stdin(std::process::Stdio::null()).output().map_err(|e| format!("curl: {e}"))?;
    let txt = String::from_utf8_lossy(&head.stdout);
    txt.lines().find_map(|l| {
        let l = l.trim();
        l.to_lowercase().starts_with("location:").then(|| l.rsplit("/tag/").next().map(|t| t.trim().trim_start_matches('v').to_string()))?
    }).filter(|v| !v.is_empty() && !v.contains(':'))
        .ok_or_else(|| format!("GitHub nao respondeu ({})", String::from_utf8_lossy(&out.stderr).trim()))
}

/// Versao nova, consultando no maximo uma vez a cada `max_age` (guarda em
/// <data_dir>/update-check.json). None: em dia, ou sem rede.
pub fn check_cached(max_age: Duration) -> Option<String> {
    let p = crate::proto::data_dir().join("update-check.json");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let cached: Value = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let fresh = cached["at"].as_u64().is_some_and(|at| now.saturating_sub(at) < max_age.as_secs());
    let latest = match cached["latest"].as_str() {
        Some(l) if fresh => l.to_string(),
        _ => {
            let l = latest().ok()?;
            let _ = std::fs::write(&p, serde_json::json!({"at": now, "latest": l}).to_string());
            l
        }
    };
    newer(&latest, current()).then_some(latest)
}

/// Baixa e instala a versao `ver`. No Windows ja reinicia o server; no
/// Linux/macOS quem chamou reinicia.
pub fn install(ver: &str) -> Result<String, String> { install_with(ver, true) }

/// Como `install`, mas sem reiniciar o server em nenhum sistema: a
/// atualizacao automatica reinicia so num momento quieto (`busy_reason`).
pub fn install_no_restart(ver: &str) -> Result<String, String> { install_with(ver, false) }

fn install_with(ver: &str, restart: bool) -> Result<String, String> {
    let ver = ver.trim_start_matches('v');
    let r = install_platform(&format!("v{ver}"), restart)?;
    let _ = std::fs::write(installed_file(), ver);
    Ok(r)
}

fn installed_file() -> PathBuf { crate::proto::data_dir().join("update-installed") }

/// Versao que o ultimo `install` deixou no disco. A janela aberta continua
/// na versao antiga ate ser reaberta: isso evita instalar a mesma de novo.
pub fn installed_marker() -> Option<String> {
    std::fs::read_to_string(installed_file()).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// O que a consulta diaria faz com uma versao nova.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Auto {
    /// `update_check = false`: nem consulta.
    Off,
    /// So avisa (pelo codigo, ou `update_auto = false`).
    Notify,
    /// Baixa, confere, instala e reinicia o server sozinho.
    Install,
}

pub fn auto_mode(check: bool, auto: bool, kind: &Kind) -> Auto {
    match (check, auto, kind) {
        (false, _, _) => Auto::Off,
        (true, true, Kind::Release) => Auto::Install,
        _ => Auto::Notify,
    }
}

/// Instalar `latest` sozinho? So se e mais nova que a rodando e que a ja
/// instalada no disco (janela velha aberta depois de uma atualizacao).
pub fn should_auto_install(latest: &str, cur: &str, installed: Option<&str>) -> bool {
    newer(latest, cur) && installed.is_none_or(|i| newer(latest, i))
}

/// Por que nao e hora de reiniciar o server, pela resposta do `list`: agente
/// trabalhando ou pedindo aprovacao, ou comando rodando num pane. None: quieto.
pub fn busy_reason(list: &Value) -> Option<String> {
    let panes = list["workspaces"].as_array().into_iter().flatten()
        .flat_map(|w| w["tabs"].as_array().into_iter().flatten())
        .flat_map(|t| t["panes"].as_array().into_iter().flatten());
    let (mut agents, mut cmds) = (0, 0);
    for p in panes {
        if matches!(p["agent"]["state"].as_str(), Some("working" | "blocked")) { agents += 1; }
        else if p["running"].as_bool() == Some(true) { cmds += 1; }
    }
    match (agents, cmds) {
        (0, 0) => None,
        (a, 0) => Some(format!("{a} agente(s) trabalhando")),
        (0, c) => Some(format!("{c} comando(s) rodando")),
        (a, c) => Some(format!("{a} agente(s) trabalhando e {c} comando(s) rodando")),
    }
}

/// Nome do pacote do release para esta plataforma (sem extensao).
pub fn package_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("duck-linux-x86_64"),
        ("linux", "aarch64") => Some("duck-linux-arm64"),
        ("macos", "aarch64") => Some("duck-macos-arm64"),
        ("windows", "x86_64") => Some("duck-windows-x86_64"),
        _ => None,
    }
}

/// Baixa `pkg`, o SHA256SUMS e a assinatura dele para `dir`; so devolve Ok se
/// o SHA256SUMS estiver assinado pela chave dos releases e o hash do pacote
/// conferir. Release sem assinatura (antes da 0.7.1) nao e aceito.
fn fetch_verified(curl: &Path, base: &str, pkg: &str, dir: &Path) -> Result<PathBuf, String> {
    fetch_verified_with(crate::sshsig::RELEASE_KEY, curl, base, pkg, dir)
}

fn fetch_verified_with(key: &str, curl: &Path, base: &str, pkg: &str, dir: &Path) -> Result<PathBuf, String> {
    for f in [pkg, "SHA256SUMS", "SHA256SUMS.sig"] {
        let out = quiet(std::process::Command::new(curl).args(["-fsSL", "--max-time", "300", "-A", "duck-update", "-o"]).arg(dir.join(f))
            .arg(format!("{base}/{f}")).stdin(std::process::Stdio::null())).output().map_err(|e| format!("baixar {f}: {e}"))?;
        if !out.status.success() {
            if f == "SHA256SUMS.sig" { return Err("release sem assinatura: atualize pelo get.sh/get.ps1".into()); }
            return Err(format!("baixar {f}: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    let sums = std::fs::read(dir.join("SHA256SUMS")).map_err(|e| e.to_string())?;
    let sig = std::fs::read_to_string(dir.join("SHA256SUMS.sig")).map_err(|e| e.to_string())?;
    crate::sshsig::verify(key, crate::sshsig::NAMESPACE, &sums, &sig)
        .map_err(|e| format!("assinatura do release: {e}"))?;
    let want = sum_for(&String::from_utf8_lossy(&sums), pkg).ok_or_else(|| format!("SHA256SUMS sem {pkg}"))?;
    let got = sha256_hex(&std::fs::read(dir.join(pkg)).map_err(|e| e.to_string())?);
    if got != want { return Err(format!("checksum nao confere: {pkg}")); }
    Ok(dir.join(pkg))
}

/// Hash de `pkg` numa linha "hash  nome" (ou "hash *nome") do SHA256SUMS.
fn sum_for(sums: &str, pkg: &str) -> Option<String> {
    sums.lines().find_map(|l| { let mut it = l.split_whitespace(); let h = it.next()?; (it.next()?.trim_start_matches('*') == pkg).then(|| h.to_lowercase()) })
}

/// Linux/macOS: baixa e confere o pacote aqui (assinatura + hash) e roda o
/// install.sh que veio dentro dele, o mesmo que o get.sh rodaria. Nada de
/// `curl | sh`: so executa o que a chave dos releases assinou.
#[cfg(not(windows))]
fn install_platform(tag: &str, _restart: bool) -> Result<String, String> {
    let name = package_name().ok_or("sem pacote pronto para esta plataforma")?;
    let pkg = format!("{name}.tar.gz");
    let tmp = TempDir(std::env::temp_dir().join(format!("duck-update-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&tmp.0);
    std::fs::create_dir_all(&tmp.0).map_err(|e| e.to_string())?;
    crate::proto::private(&tmp.0, 0o700);
    let base = format!("https://github.com/{}/releases/download/{tag}", repo());
    let file = fetch_verified(Path::new("curl"), &base, &pkg, &tmp.0)?;
    let out = quiet(std::process::Command::new("tar").arg("xzf").arg(&file).arg("-C").arg(&tmp.0).stdin(std::process::Stdio::null()))
        .output().map_err(|e| format!("tar: {e}"))?;
    if !out.status.success() { return Err(format!("extrair o pacote: {}", String::from_utf8_lossy(&out.stderr).trim())); }
    let script = tmp.0.join(name).join("install.sh");
    if !script.is_file() { return Err("pacote sem install.sh".into()); }
    let out = quiet(std::process::Command::new("bash").arg(&script)
        .env("DUCK_VERSION", tag).env("DUCK_REPO", repo()).env("DUCK_NO_WIZARD", "1").stdin(std::process::Stdio::null()))
        .output().map_err(|e| format!("bash: {e}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() { Ok(text) } else { Err(text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("instalador falhou").trim().to_string()) }
}

/// Windows sem PowerShell: o Defender acusa como trojan um exe que chama
/// `pwsh` para baixar e rodar script (`irm | iex`, `-ExecutionPolicy Bypass`).
/// Aqui e o que o get.ps1 + install.ps1 fazem numa atualizacao: baixa o
/// pacote com curl.exe, confere o SHA256, extrai com tar.exe, troca os
/// binarios (exe em uso: renomeia e copia o novo) e reinicia o server.
#[cfg(windows)]
fn install_platform(tag: &str, restart: bool) -> Result<String, String> {
    use std::path::Path;
    const PKG: &str = "duck-windows-x86_64.zip";
    let exe = crate::proto::current_exe().map_err(|e| e.to_string())?;
    let bin = exe.parent().ok_or("pasta do duck.exe")?.to_path_buf();
    let root = bin.parent().ok_or("pasta da instalacao")?.to_path_buf();
    if !root.join("install.ps1").is_file() { return Err(format!("{} nao e uma instalacao do release", root.display())); }

    let tmp = TempDir(std::env::temp_dir().join(format!("duck-update-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&tmp.0);
    let new = tmp.0.join("pkg");
    std::fs::create_dir_all(&new).map_err(|e| e.to_string())?;
    let sys = std::env::var("SystemRoot").map(|r| Path::new(&r).join("System32")).unwrap_or_else(|_| PathBuf::from(r"C:\Windows\System32"));
    let run = |c: &mut std::process::Command, what: &str| -> Result<(), String> {
        let out = quiet(c.stdin(std::process::Stdio::null())).output().map_err(|e| format!("{what}: {e}"))?;
        if out.status.success() { Ok(()) } else { Err(format!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim())) }
    };
    let base = format!("https://github.com/{}/releases/download/{tag}", repo());
    fetch_verified(&sys.join("curl.exe"), &base, PKG, &tmp.0)?;
    run(std::process::Command::new(sys.join("tar.exe")).arg("-xf").arg(tmp.0.join(PKG)).arg("-C").arg(&new), "extrair o pacote")?;
    if !new.join("duck.exe").is_file() || !new.join("duckw.exe").is_file() { return Err("pacote sem duck.exe/duckw.exe".into()); }

    // Arquivos da instalacao (extensoes antigas saem, como no get.ps1).
    let _ = std::fs::remove_dir_all(root.join("extensions"));
    copy_tree(&new, &root).map_err(|e| format!("copiar para {}: {e}", root.display()))?;
    // Binarios: um exe em uso nao pode ser sobrescrito, mas pode ser renomeado.
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    for n in ["duck", "duckw"] {
        let dst = bin.join(format!("{n}.exe"));
        if dst.exists() { std::fs::rename(&dst, bin.join(format!("{n}.old-{stamp}.exe"))).map_err(|e| format!("{n}.exe: {e}"))?; }
        std::fs::copy(new.join(format!("{n}.exe")), &dst).map_err(|e| format!("{n}.exe: {e}"))?;
    }
    if let Ok(rd) = std::fs::read_dir(&bin) {
        for e in rd.flatten() { if e.file_name().to_string_lossy().contains(".old-") { let _ = std::fs::remove_file(e.path()); } }
    }
    let _ = std::fs::copy(new.join("assets").join("duck.ico"), bin.join("duck.ico"));
    let _ = std::fs::copy(new.join("extensions").join("claude-usage").join("statusline.ps1"), bin.join("duck-statusline.ps1"));

    // Server rodando: reinicia com o binario novo (os shells continuam). De
    // dentro de um pane o token do pane nao pode reiniciar: sai do ambiente.
    if restart { let _ = quiet(std::process::Command::new(bin.join("duck.exe")).args(["cli", "restart-server"])
        .env_remove("DUCK_TOKEN").env_remove("DUCK_PANE").env_remove("LASSO_TOKEN").env_remove("LASSO_PANE")
        .stdin(std::process::Stdio::null())).output(); }
    Ok(format!("Duck {tag} instalado em {}", root.display()))
}

#[cfg(windows)]
fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dst = to.join(e.file_name());
        if e.file_type()?.is_dir() { copy_tree(&e.path(), &dst)?; } else { std::fs::copy(e.path(), dst)?; }
    }
    Ok(())
}

/// Apaga a pasta quando sai de escopo (deu certo ou nao).
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

/// SHA-256 em hexa (minusculo), para conferir o pacote sem depender de ferramenta externa.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 { w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]); }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 { h[i] = h[i].wrapping_add(v[i]); }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// Trocar uma instalacao pelo codigo pela do release da para fazer aqui? No
/// Linux/macOS o get.sh instala no mesmo ~/.local/bin que o install.sh. No
/// Windows o clone tem os binarios em <clone>\bin (no PATH) e o release vai
/// para %LOCALAPPDATA%\Duck pelo get.ps1: fica com quem instalou.
pub const CAN_SWITCH: bool = !cfg!(windows);

fn source_hint(root: &str) -> String {
    let at = if root.is_empty() { "na pasta do clone".to_string() } else { format!("em {root}") };
    if CAN_SWITCH {
        let src = if root.is_empty() { format!("git pull e ./install.sh {at}") } else { "duck update --source (git pull + ./install.sh, compila)".to_string() };
        format!("instalado pelo codigo. duck update --release (ou Ctrl+Shift+P > Atualizar o Duck: trocar pelo release) passa para a instalacao do release, que se atualiza sozinha; ou {src}")
    } else {
        format!("instalado pelo codigo: atualize {at} com git pull e pwsh -File .\\install.ps1. Para atualizar sozinho, instale pelo release (get.ps1) e tire {} do PATH: https://github.com/{}#install",
            if root.is_empty() { "o bin do clone".to_string() } else { format!("{root}\\bin") }, repo())
    }
}

/// O que dizer quando ha versao nova (aviso da janela e `duck update --check`).
pub fn how_to(latest: &str) -> String {
    match kind() {
        Kind::Release => format!("Duck {latest} disponivel (esta: {}) · Ctrl+Shift+P > Atualizar o Duck (update_auto = true atualiza sozinho)", current()),
        Kind::Source(root) => format!("Duck {latest} disponivel (esta: {}) · {}", current(), source_hint(&root)),
    }
}

pub const USAGE: &str = "uso: duck update [--check | --release | --source]
  (sem opcao)  baixa, confere e instala o ultimo release (instalacao pelo release)
  --check      so diz se ha versao nova e como atualizar
  --release    instalacao pelo codigo: troca pela do release (Linux: get.sh, nos
               mesmos ~/.local/bin/duck e duckw); dai em diante `duck update` atualiza sozinho
  --source     instalacao pelo codigo: git pull --ff-only + ./install.sh no clone
               (compila: precisa do cargo no PATH)";

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Mode { Auto, Check, Release, Source, Help }

pub fn parse_args(args: &[String]) -> Result<Mode, String> {
    let mut mode = Mode::Auto;
    for a in args {
        let m = match a.as_str() {
            "--check" => Mode::Check,
            "--release" => Mode::Release,
            "--source" => Mode::Source,
            "-h" | "--help" => return Ok(Mode::Help),
            _ => return Err(format!("opcao desconhecida: {a}")),
        };
        if mode != Mode::Auto && mode != m { return Err("use so uma de --check, --release, --source".into()); }
        mode = m;
    }
    Ok(mode)
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    UpToDate,
    /// Baixa e instala o release; `switch`: era instalacao pelo codigo.
    Install { switch: bool },
    /// git pull + install no clone.
    Pull(String),
    Refuse(String),
}

/// O que fazer. `latest` e None no --source (nao precisa da rede).
pub fn plan(mode: Mode, kind: &Kind, latest: Option<&str>, cur: &str, can_switch: bool) -> Plan {
    match (mode, kind) {
        (Mode::Source, Kind::Release) => Plan::Refuse("instalado pelo release: use duck update (sem --source)".into()),
        (Mode::Source, Kind::Source(root)) if root.is_empty() =>
            Plan::Refuse("nao sei onde esta o clone (instalado antes do <data_dir>/install-kind existir): rode git pull e ./install.sh na pasta do clone uma vez, ou use duck update --release".into()),
        (Mode::Source, Kind::Source(_)) if !can_switch => Plan::Refuse(source_hint_for(kind)),
        (Mode::Source, Kind::Source(root)) => Plan::Pull(root.clone()),
        _ => {
            let Some(latest) = latest else { return Plan::Refuse("sem a versao do ultimo release".into()) };
            match (mode, kind) {
                (Mode::Release, Kind::Source(_)) if !can_switch => Plan::Refuse(source_hint_for(kind)),
                // Trocar pelo release na mesma versao vale (as proximas se atualizam); voltar versao, nao.
                (Mode::Release, Kind::Source(_)) if newer(cur, latest) =>
                    Plan::Refuse(format!("o ultimo release ({latest}) e mais antigo que esta ({cur}); nada feito")),
                (Mode::Release, Kind::Source(_)) => Plan::Install { switch: true },
                _ if !newer(latest, cur) => Plan::UpToDate,
                (_, Kind::Release) => Plan::Install { switch: false },
                (_, Kind::Source(_)) => Plan::Refuse(source_hint_for(kind)),
            }
        }
    }
}

fn source_hint_for(kind: &Kind) -> String {
    match kind { Kind::Source(root) => source_hint(root), Kind::Release => String::new() }
}

/// Primeiro `name` executavel nas pastas do PATH (para ver se um binario
/// velho passa na frente do que acabou de ser instalado).
#[cfg_attr(windows, allow(dead_code))]
fn first_on_path(dirs: impl IntoIterator<Item = PathBuf>, name: &str, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    dirs.into_iter().map(|d| d.join(name)).find(|p| exists(p))
}

/// Aviso quando outro `duck` vem antes de ~/.local/bin no PATH.
#[cfg(not(windows))]
pub fn shadow_warning() -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let want = PathBuf::from(home).join(".local/bin/duck");
    let path = std::env::var_os("PATH")?;
    let first = first_on_path(std::env::split_paths(&path), "duck", |p| p.is_file())?;
    let same = |a: &Path, b: &Path| a == b || std::fs::canonicalize(a).ok().zip(std::fs::canonicalize(b).ok()).is_some_and(|(x, y)| x == y);
    (!same(&first, &want)).then(|| format!("atencao: {} vem antes de {} no PATH; apague-o ou ponha ~/.local/bin antes no PATH", first.display(), want.display()))
}

/// `duck update --source`: git pull --ff-only + ./install.sh no clone, na
/// frente do usuario (o install.sh compila e pode perguntar coisas).
#[cfg(not(windows))]
fn pull_and_install(root: &str) -> Result<(), String> {
    let dir = Path::new(root);
    if !is_clone(dir) { return Err(format!("{root} nao e um clone do Duck (Cargo.toml + install.sh)")); }
    let home_cargo = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo/bin/cargo")).is_some_and(|p| p.is_file());
    let cargo = std::process::Command::new("cargo").arg("--version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
    if !cargo && !home_cargo { return Err("cargo nao encontrado (o ./install.sh compila). Use duck update --release, ou compile onde houver Rust".into()); }
    let run = |c: &mut std::process::Command, what: &str| -> Result<(), String> {
        match c.status() { Ok(s) if s.success() => Ok(()), Ok(s) => Err(format!("{what} falhou ({s})")), Err(e) => Err(format!("{what}: {e}")) }
    };
    run(std::process::Command::new("git").arg("-C").arg(dir).args(["pull", "--ff-only"]), "git pull")?;
    run(std::process::Command::new("bash").arg(dir.join("install.sh")), "./install.sh")
}

#[cfg(windows)]
fn pull_and_install(root: &str) -> Result<(), String> { Err(source_hint(root)) }

/// `duck update [--check | --release | --source]`.
pub fn main(args: &[String]) -> i32 {
    let mode = match parse_args(args) {
        Ok(Mode::Help) => { println!("{USAGE}"); return 0; }
        Ok(m) => m,
        Err(e) => { eprintln!("duck update: {e}\n{USAGE}"); return 2; }
    };
    let kind = kind();
    let latest = if mode == Mode::Source { None } else {
        match latest() { Ok(l) => Some(l), Err(e) => { eprintln!("duck update: {e}"); return 1 } }
    };
    if mode == Mode::Check {
        match latest.as_deref() {
            Some(l) if newer(l, current()) => println!("{}", how_to(l)),
            _ => println!("Duck {} ja e a ultima versao", current()),
        }
        return 0;
    }
    match plan(mode, &kind, latest.as_deref(), current(), CAN_SWITCH) {
        Plan::UpToDate => { println!("Duck {} ja e a ultima versao", current()); 0 }
        Plan::Refuse(m) => { eprintln!("duck update: {m}"); 1 }
        Plan::Pull(root) => match pull_and_install(&root) {
            Ok(()) => { println!("Duck atualizado pelo codigo em {root}. Reinicie o server para usar: Ctrl+Shift+P > Reiniciar server (os shells continuam)."); 0 }
            Err(e) => { eprintln!("duck update: {e}"); 1 }
        },
        Plan::Install { switch } => {
            let latest = latest.unwrap_or_default();
            if switch { println!("Trocando a instalacao pelo codigo ({}) pela do release {latest}...", current()); }
            else { println!("Atualizando {} -> {latest}...", current()); }
            match install(&latest) {
                Ok(_) => {
                    println!("Duck {latest} instalado.");
                    if switch { println!("Agora e instalacao do release: o proximo `duck update` atualiza sozinho. O clone fica onde esta (nao e mais usado)."); }
                    #[cfg(not(windows))]
                    {
                        if let Some(w) = shadow_warning() { println!("{w}"); }
                        println!("Reinicie o server para usar: Ctrl+Shift+P > Reiniciar server (os shells continuam).");
                    }
                    0
                }
                Err(e) => { eprintln!("duck update: {e}"); 1 }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions() {
        assert!(newer("0.1.10", "0.1.9"));
        assert!(newer("v0.2.0", "0.1.9"));
        assert!(newer("1.0", "0.9.9"));
        assert!(!newer("0.1.3", "0.1.3"));
        assert!(!newer("0.1.2", "0.1.3"));
        assert!(!newer("0.1.3", "0.1.3.0"));
    }

    /// Release de mentira em file:// assinado pela chave de TESTE do sshsig.
    #[cfg(unix)]
    fn fake_release(dir: &Path, pkg: &[u8], sums: &str, sig: Option<&str>) -> String {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("pkg.bin"), pkg).unwrap();
        std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
        if let Some(s) = sig { std::fs::write(dir.join("SHA256SUMS.sig"), s).unwrap(); }
        format!("file://{}", dir.display())
    }

    #[cfg(unix)]
    const TEST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEe582rBMAEd4/Asnyx7ko5i53NcRTqtKTCfiKmjyahF test";
    #[cfg(unix)]
    const SUMS: &str = "957cd7f69dd2d4e3ca7b34fe699a1b67fe3cd21b10cd2bb31be130624386b350  pkg.bin\n";
    #[cfg(unix)]
    const SIG: &str = "-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgR7nzasEwAR3j8CyfLHuSjmLnc1
xFOq0pMJ+IqaPJqEUAAAAMZHVjay1yZWxlYXNlAAAAAAAAAAZzaGE1MTIAAABTAAAAC3Nz
aC1lZDI1NTE5AAAAQDVab9isdAeyqmSH7UGrjCVhuuFc2PCLH5pG4t8tm738S4Mfuj3185
dtYWVHfD8Z/YK/HHYrOj7F3Zlsg+QqEQA=
-----END SSH SIGNATURE-----
";

    #[cfg(unix)]
    #[test]
    fn pacote_assinado() {
        let root = std::env::temp_dir().join(format!("duck-sig-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let curl = Path::new("curl");
        let run = |name: &str, pkg: &[u8], sums: &str, sig: Option<&str>| {
            let src = root.join(name).join("rel");
            let base = fake_release(&src, pkg, sums, sig);
            let out = root.join(name).join("out");
            std::fs::create_dir_all(&out).unwrap();
            fetch_verified_with(TEST_KEY, curl, &base, "pkg.bin", &out).map(|_| ())
        };
        assert_eq!(run("ok", b"pacote de teste\n", SUMS, Some(SIG)), Ok(()));
        // Pacote trocado, SHA256SUMS assinado intacto: o hash nao confere.
        assert!(run("pkg", b"pacote do atacante\n", SUMS, Some(SIG)).unwrap_err().contains("checksum"));
        // Pacote e SHA256SUMS trocados juntos: a assinatura nao confere.
        let evil = format!("{}  pkg.bin\n", sha256_hex(b"pacote do atacante\n"));
        assert!(run("sums", b"pacote do atacante\n", &evil, Some(SIG)).unwrap_err().contains("assinatura"));
        // Sem .sig (release antigo ou removido): recusa.
        assert!(run("nosig", b"pacote de teste\n", SUMS, None).unwrap_err().contains("sem assinatura"));
        // Assinado por outra chave (a dos releases nao assinou este).
        assert!(fetch_verified(curl, &format!("file://{}", root.join("ok").join("rel").display()), "pkg.bin", &root.join("ok").join("out")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sum_por_nome() {
        assert_eq!(sum_for("AA  a.zip\nbb *b.tar.gz\n", "b.tar.gz").as_deref(), Some("bb"));
        assert_eq!(sum_for("aa  a.zip\n", "a.zip").as_deref(), Some("aa"));
        assert_eq!(sum_for("aa  a.zip.old\n", "a.zip"), None);
    }

    #[test]
    fn sha256() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(sha256_hex(long), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(sha256_hex(&[b'a'; 1000]), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
    }

    #[test]
    fn repo_from_cargo() {
        assert_eq!(repo(), "herlondf/duck");
    }

    fn args(a: &[&str]) -> Vec<String> { a.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn parse() {
        assert_eq!(parse_args(&args(&[])), Ok(Mode::Auto));
        assert_eq!(parse_args(&args(&["--check"])), Ok(Mode::Check));
        assert_eq!(parse_args(&args(&["--release"])), Ok(Mode::Release));
        assert_eq!(parse_args(&args(&["--source"])), Ok(Mode::Source));
        assert_eq!(parse_args(&args(&["--release", "--release"])), Ok(Mode::Release));
        assert_eq!(parse_args(&args(&["--release", "-h"])), Ok(Mode::Help));
        assert!(parse_args(&args(&["--release", "--source"])).is_err());
        assert!(parse_args(&args(&["--force"])).is_err());
    }

    #[test]
    fn plans() {
        let src = Kind::Source("/c".into());
        let nowhere = Kind::Source(String::new());
        let rel = Kind::Release;
        // Release: atualiza so se tem versao nova.
        assert_eq!(plan(Mode::Auto, &rel, Some("0.1.8"), "0.1.2", true), Plan::Install { switch: false });
        assert_eq!(plan(Mode::Auto, &rel, Some("0.1.8"), "0.1.8", true), Plan::UpToDate);
        assert_eq!(plan(Mode::Release, &rel, Some("0.1.8"), "0.1.2", true), Plan::Install { switch: false });
        // Pelo codigo, sem flag: nao troca nada, explica.
        // A dica muda por sistema: no Windows a troca e pelo get.ps1.
        let hint = if CAN_SWITCH { "--release" } else { "get.ps1" };
        assert!(matches!(plan(Mode::Auto, &nowhere, Some("0.1.8"), "0.1.2", true), Plan::Refuse(m) if m.contains(hint)));
        assert_eq!(plan(Mode::Auto, &src, Some("0.1.8"), "0.1.8", true), Plan::UpToDate);
        // --release: troca, mesmo na mesma versao; nao volta versao; nao no Windows.
        assert_eq!(plan(Mode::Release, &nowhere, Some("0.1.8"), "0.1.2", true), Plan::Install { switch: true });
        assert_eq!(plan(Mode::Release, &src, Some("0.1.8"), "0.1.8", true), Plan::Install { switch: true });
        assert!(matches!(plan(Mode::Release, &src, Some("0.1.8"), "0.1.9", true), Plan::Refuse(_)));
        assert!(matches!(plan(Mode::Release, &src, Some("0.1.8"), "0.1.2", false), Plan::Refuse(_)));
        // --source: so com o clone conhecido, sem rede.
        assert_eq!(plan(Mode::Source, &src, None, "0.1.2", true), Plan::Pull("/c".into()));
        assert!(matches!(plan(Mode::Source, &nowhere, None, "0.1.2", true), Plan::Refuse(m) if m.contains("--release")));
        assert!(matches!(plan(Mode::Source, &rel, None, "0.1.2", true), Plan::Refuse(_)));
        assert!(matches!(plan(Mode::Source, &src, None, "0.1.2", false), Plan::Refuse(_)));
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("duck-upd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_clone(dir: &Path) {
        std::fs::create_dir_all(dir.join("extensions")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"duck\"\nversion = \"0.1.2\"\n").unwrap();
        std::fs::write(dir.join(if cfg!(windows) { "install.ps1" } else { "install.sh" }), "").unwrap();
    }

    #[test]
    fn kind_from_file() {
        let d = tmp("file");
        assert_eq!(kind_from(Some("release\n"), None, &d), Kind::Release);
        assert_eq!(kind_from(Some("source /home/u/duck\n"), None, &d), Kind::Source("/home/u/duck".into()));
        // "source" sem pasta e sem arquivo: Source(""), sem cair em panic.
        assert_eq!(kind_from(Some("source"), None, &d), Kind::Source(String::new()));
        assert_eq!(kind_from(None, Some(&d.join("bin").join("duck")), &d), Kind::Source(String::new()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn kind_finds_clone() {
        let d = tmp("clone");
        let clone = d.join("src").join("duck");
        fake_clone(&clone);
        let data = d.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let local_bin = d.join(".local").join("bin").join("duck");
        // Copia em ~/.local/bin, sem pista: nao sabe.
        assert_eq!(kind_from(None, Some(&local_bin), &data), Kind::Source(String::new()));
        // Rodando de <clone>/target/release/duck.
        let built = clone.join("target").join("release").join("duck");
        assert_eq!(kind_from(None, Some(&built), &data), Kind::Source(clone.display().to_string()));
        // Pelo link das extensoes do install.sh --extensions.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(clone.join("extensions"), data.join("extensions")).unwrap();
            assert_eq!(kind_from(None, Some(&local_bin), &data), Kind::Source(clone.display().to_string()));
        }
        // Outro projeto Rust nao e o Duck.
        let other = d.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("Cargo.toml"), "[package]\nname = \"ferrum\"\n").unwrap();
        std::fs::write(other.join("install.sh"), "").unwrap();
        assert!(!is_clone(&other));
        assert!(is_clone(&clone));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn auto_modes() {
        let rel = Kind::Release;
        let src = Kind::Source("/c".into());
        assert_eq!(auto_mode(true, true, &rel), Auto::Install);
        assert_eq!(auto_mode(true, false, &rel), Auto::Notify);
        assert_eq!(auto_mode(false, true, &rel), Auto::Off);
        // Pelo codigo nunca se instala sozinho.
        assert_eq!(auto_mode(true, true, &src), Auto::Notify);
        assert_eq!(auto_mode(false, false, &src), Auto::Off);
    }

    #[test]
    fn auto_install_once() {
        assert!(should_auto_install("0.4.0", "0.3.0", None));
        assert!(!should_auto_install("0.3.0", "0.3.0", None));
        // Ja instalada no disco, janela velha aberta: nao repete.
        assert!(!should_auto_install("0.4.0", "0.3.0", Some("0.4.0")));
        assert!(should_auto_install("0.4.1", "0.3.0", Some("0.4.0")));
        // Marcador de uma versao antiga (voltou de versao a mao): instala.
        assert!(should_auto_install("0.4.0", "0.3.0", Some("0.2.0")));
    }

    #[test]
    fn busy() {
        let list = |panes: Value| json!({"workspaces": [{"tabs": [{"panes": panes}]}]});
        assert_eq!(busy_reason(&json!({})), None);
        assert_eq!(busy_reason(&list(json!([{"agent": null}, {"agent": {"state": "done"}}, {"agent": {"state": "idle"}, "running": false}]))), None);
        assert_eq!(busy_reason(&list(json!([{"agent": {"state": "working"}}]))), Some("1 agente(s) trabalhando".into()));
        assert_eq!(busy_reason(&list(json!([{"agent": {"state": "blocked"}}, {"running": true}]))), Some("1 agente(s) trabalhando e 1 comando(s) rodando".into()));
        assert_eq!(busy_reason(&list(json!([{"running": true}, {"running": true}]))), Some("2 comando(s) rodando".into()));
    }

    #[test]
    fn path_shadow() {
        let dirs = vec![PathBuf::from("/old/bin"), PathBuf::from("/home/u/.local/bin")];
        let has = |only: &'static str| move |p: &Path| p.starts_with(only);
        assert_eq!(first_on_path(dirs.clone(), "duck", has("/home/u")), Some(PathBuf::from("/home/u/.local/bin/duck")));
        assert_eq!(first_on_path(dirs.clone(), "duck", |_| true), Some(PathBuf::from("/old/bin/duck")));
        assert_eq!(first_on_path(dirs, "duck", |_| false), None);
    }
}
