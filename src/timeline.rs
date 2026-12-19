//! Linha do tempo dos agentes: "Ctrl+Z para agentes".
//!
//! A cada evento do agente (pedido, antes de cada ferramenta, fim do turno),
//! o `duck hook` tira uma foto da pasta do projeto, com qualquer agente: o
//! que mudou no disco entra, seja edicao pela ferramenta do agente, `sed -i`,
//! `npm install` ou um script. A foto e um commit do git num ref escondido
//! (`refs/duck/timeline/<sessao>`), montado num indice proprio
//! (`<git>/duck-timeline.index`): branch, HEAD e o index do usuario nao mudam.
//!
//! Cada foto diz o que causou a mudanca desde a anterior (as ferramentas que
//! rodaram no meio); sem mudanca, nao vira foto. Mudanca entre turnos (sem
//! ferramenta do agente no meio) aparece como "fora do agente".
//!
//! `duck timeline` lista; `duck rewind N` volta a pasta para depois do passo
//! N; `duck rewind --undo N` desfaz so o passo N. Voltar tira uma foto antes,
//! entao voltar tambem se desfaz.
//!
//! Limites: arquivo nao rastreado acima de `MAX_FILE` nao entra; o que o
//! .gitignore ignora tambem nao. Foto que passa de `SLOW` desliga a linha do
//! tempo naquele repo (`<git>/duck-timeline.off`, aparece no duck doctor).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const REF_PREFIX: &str = "refs/duck/timeline/";
const MARK: &str = "duck-timeline:";
pub const MAX_FILE: u64 = 32 << 20;
const SLOW: Duration = Duration::from_secs(2);
/// Sessoes guardadas por repositorio (as mais antigas saem).
const KEEP_SESSIONS: usize = 30;

pub struct Repo {
    /// Raiz da worktree.
    pub top: PathBuf,
    /// Pasta do git desta worktree (absoluta).
    pub git_dir: PathBuf,
}

/// Arvore vazia do git (existe em todo repositorio).
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Git para as fotos: bytes exatos. Sem atributos (GIT_ATTR_SOURCE = arvore
/// vazia, git 2.42+) e sem autocrlf, nada e convertido (eol, CRLF) nem passa
/// por filtro (Git LFS, clean/smudge): voltar devolve o arquivo como estava e
/// tirar a foto nao roda programa do repositorio.
fn git_cmd(top: &Path, index: Option<&Path>) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(top).args(["-c", "core.quotepath=off", "-c", "core.safecrlf=false", "-c", "core.autocrlf=false", "-c", "core.eol=lf"]);
    c.env("GIT_ATTR_SOURCE", EMPTY_TREE);
    // O arquivo global de atributos tambem fica de fora (caminho que nao existe).
    c.arg("-c").arg(format!("core.attributesFile={}", top.join(".git").join("duck-timeline-sem-atributos").display()));
    if let Some(i) = index { c.env("GIT_INDEX_FILE", i); }
    // commit-tree sem user.name configurado falharia.
    c.env("GIT_AUTHOR_NAME", "Duck").env("GIT_AUTHOR_EMAIL", "duck@localhost")
        .env("GIT_COMMITTER_NAME", "Duck").env("GIT_COMMITTER_EMAIL", "duck@localhost");
    c.stdin(Stdio::null());
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
    c
}

fn run(mut c: Command) -> Result<String, String> {
    let out = c.output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).trim().to_string()); }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn run_in(mut c: Command, input: &[u8]) -> Result<String, String> {
    use std::io::Write;
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut ch = c.spawn().map_err(|e| format!("git: {e}"))?;
    ch.stdin.take().unwrap().write_all(input).map_err(|e| e.to_string())?;
    let out = ch.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() { return Err(String::from_utf8_lossy(&out.stderr).trim().to_string()); }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

impl Repo {
    pub fn at(cwd: &str) -> Option<Repo> {
        let mut c = Command::new("git");
        c.arg("-C").arg(cwd).args(["rev-parse", "--show-toplevel", "--absolute-git-dir"]).stdin(Stdio::null());
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
        let out = run(c).ok()?;
        let mut l = out.lines();
        Some(Repo { top: PathBuf::from(l.next()?.trim()), git_dir: PathBuf::from(l.next()?.trim()) })
    }

    fn git(&self) -> Command { git_cmd(&self.top, None) }
    fn index(&self) -> PathBuf { self.git_dir.join("duck-timeline.index") }
    fn state_dir(&self) -> PathBuf { self.git_dir.join("duck-timeline") }
    pub fn off_reason(&self) -> Option<String> { std::fs::read_to_string(self.git_dir.join("duck-timeline.off")).ok() }

    fn rev(&self, r: &str) -> Option<String> {
        let mut c = self.git();
        c.args(["rev-parse", "-q", "--verify", r]);
        run(c).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// Arvore da pasta agora (indice proprio; sem os nao rastreados grandes).
    fn tree_now(&self, max_file: u64) -> Result<String, String> {
        let idx = self.index();
        // Primeira vez: copia o index do usuario, que tem o cache de stat
        // (sem ele o git releria todos os arquivos).
        if !idx.exists() {
            let real = self.git_dir.join("index");
            if real.exists() { let _ = std::fs::copy(&real, &idx); }
        }
        let mut c = self.git();
        c.args(["ls-files", "-o", "-z", "--exclude-standard"]);
        let big: Vec<String> = run(c)?.split('\0').filter(|p| !p.is_empty())
            .filter(|p| std::fs::metadata(self.top.join(p)).is_ok_and(|m| m.len() > max_file))
            .map(|p| format!(":(exclude,literal){p}")).collect();
        let mut args: Vec<String> = ["add", "-A", "--", "."].iter().map(|s| s.to_string()).collect();
        args.extend(big);
        // Outro hook (ferramentas em paralelo) com o indice preso: espera um pouco.
        let mut last = String::new();
        for _ in 0..20 {
            let mut c = git_cmd(&self.top, Some(&idx));
            c.args(&args);
            match run(c) {
                Ok(_) => { last.clear(); break; }
                Err(e) if e.contains("index.lock") => { last = e; std::thread::sleep(Duration::from_millis(100)); }
                Err(e) => return Err(e),
            }
        }
        if !last.is_empty() { return Err(last); }
        let mut c = git_cmd(&self.top, Some(&idx));
        c.arg("write-tree");
        Ok(run(c)?.trim().to_string())
    }

    fn pending_file(&self, session: &str) -> PathBuf { self.state_dir().join(format!("{session}.pending")) }

    fn take_pending(&self, session: &str) -> Vec<String> {
        let f = self.pending_file(session);
        let v = std::fs::read_to_string(&f).unwrap_or_default().lines().map(str::to_string).filter(|l| !l.is_empty()).collect();
        let _ = std::fs::remove_file(&f);
        v
    }

    fn add_pending(&self, session: &str, label: &str) {
        use std::io::Write;
        let _ = std::fs::create_dir_all(self.state_dir());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.pending_file(session)) {
            let _ = writeln!(f, "{}", label.replace('\n', " "));
        }
    }

    /// Foto agora. `labels`: o que causou a mudanca desde a anterior. Sem
    /// mudanca, nao grava (devolve None). O primeiro da sessao sempre grava
    /// (o ponto de partida).
    pub fn snapshot(&self, session: &str, labels: &[String], meta: Value, max_file: u64) -> Result<Option<String>, String> {
        let r = format!("{REF_PREFIX}{session}");
        for _ in 0..3 {
            let tree = self.tree_now(max_file)?;
            let prev = self.rev(&r);
            if let Some(p) = &prev {
                if self.rev(&format!("{p}^{{tree}}")).as_deref() == Some(tree.as_str()) { return Ok(None); }
            }
            let title = labels.first().cloned().unwrap_or_else(|| "foto".into());
            let mut m = meta.clone();
            m["labels"] = json!(labels);
            m["head"] = json!(self.rev("HEAD"));
            m["top"] = json!(self.top.to_string_lossy());
            let msg = format!("{title}\n\n{MARK} {m}\n");
            let mut c = self.git();
            c.args(["commit-tree", &tree]);
            if let Some(p) = &prev { c.args(["-p", p]); }
            let commit = run_in(c, msg.as_bytes())?.trim().to_string();
            // CAS: outro hook gravou no meio? Refaz em cima do dele.
            let mut c = self.git();
            c.args(["update-ref", &r, &commit, prev.as_deref().unwrap_or("0000000000000000000000000000000000000000")]);
            if run(c).is_ok() { return Ok(Some(commit)); }
        }
        Err("linha do tempo: outro processo gravando ao mesmo tempo".into())
    }

    /// Sessoes com linha do tempo neste repositorio, a mais recente primeiro.
    pub fn sessions(&self) -> Vec<(String, u64)> {
        let mut c = self.git();
        c.args(["for-each-ref", "--sort=-committerdate", "--format=%(refname)%09%(committerdate:unix)", REF_PREFIX]);
        run(c).unwrap_or_default().lines().filter_map(|l| {
            let (r, t) = l.split_once('\t')?;
            Some((r.strip_prefix(REF_PREFIX)?.to_string(), t.trim().parse().unwrap_or(0)))
        }).collect()
    }

    /// Fotos da sessao, da primeira (ponto de partida) a ultima.
    pub fn steps(&self, session: &str) -> Vec<Step> {
        let mut c = self.git();
        c.args(["log", "-n", "2000", "--first-parent", "--format=%H%x1f%T%x1f%ct%x1f%B%x1e", &format!("{REF_PREFIX}{session}")]);
        let mut v: Vec<Step> = run(c).unwrap_or_default().split('\x1e').filter_map(|rec| {
            let mut f = rec.trim_start_matches('\n').splitn(4, '\x1f');
            let (commit, tree, at, body) = (f.next()?, f.next()?, f.next()?, f.next()?);
            let meta: Value = body.lines().find_map(|l| l.strip_prefix(MARK)).and_then(|j| serde_json::from_str(j.trim()).ok())?;
            Some(Step { commit: commit.into(), tree: tree.into(), at: at.trim().parse().unwrap_or(0), meta })
        }).collect();
        v.reverse();
        v
    }

    /// Volta a pasta para a foto `target` (arquivos so; commits e branch
    /// ficam). Antes tira uma foto do estado atual. Devolve (restaurados, apagados).
    pub fn restore(&self, session: &str, target: &str, why: &str) -> Result<(usize, usize), String> {
        self.snapshot(session, &[format!("antes de {why}")], json!({"event": "rewind"}), MAX_FILE)?;
        let cur = self.tree_now(MAX_FILE)?;
        let r = self.write_tree_to_disk(target, &cur)?;
        self.snapshot(session, &[why.to_string()], json!({"event": "rewind"}), MAX_FILE)?;
        Ok(r)
    }

    /// Poe a arvore `target` na pasta, sabendo que hoje ela e `cur`: so mexe
    /// no que difere, com os bytes exatos. (restaurados, apagados).
    fn write_tree_to_disk(&self, target: &str, cur: &str) -> Result<(usize, usize), String> {
        // Criados depois do ponto: saem.
        let mut c = self.git();
        c.args(["diff", "--name-only", "-z", "--no-renames", "--diff-filter=A", target, cur]);
        let gone: Vec<String> = run(c)?.split('\0').filter(|p| !p.is_empty()).map(String::from).collect();
        for p in &gone { let _ = std::fs::remove_file(self.top.join(p)); }
        // Mudados ou apagados depois do ponto: voltam como eram.
        let mut c = self.git();
        c.args(["diff", "--name-only", "-z", "--no-renames", "--diff-filter=DMT", target, cur]);
        let back = run(c)?;
        let n = back.split('\0').filter(|p| !p.is_empty()).count();
        if n > 0 {
            let tmp = self.state_dir().join("restore.index");
            let _ = std::fs::create_dir_all(self.state_dir());
            let _ = std::fs::remove_file(&tmp);
            let mut c = git_cmd(&self.top, Some(&tmp));
            c.args(["read-tree", target]);
            run(c)?;
            let mut c = git_cmd(&self.top, Some(&tmp));
            c.args(["checkout-index", "-f", "-z", "--stdin"]);
            run_in(c, back.as_bytes())?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok((n, gone.len()))
    }

    /// Worktree recem-criada (limpa): poe nela os arquivos da foto `commit`.
    /// O que nao e do git (copiado pelo .duck-worktree.json) fica.
    pub fn checkout_snapshot(&self, commit: &str) -> Result<(usize, usize), String> {
        let head = self.rev("HEAD^{tree}").ok_or("worktree sem HEAD")?;
        self.write_tree_to_disk(commit, &head)
    }

    /// Desfaz so a mudanca de `from` para `to`, mantendo o que veio depois:
    /// merge de tres vias (base `to`, de um lado o estado atual, do outro
    /// `from`). Conflito: nada muda.
    pub fn undo(&self, session: &str, from: &str, to: &str, why: &str) -> Result<(), String> {
        self.snapshot(session, &[format!("antes de {why}")], json!({"event": "rewind"}), MAX_FILE)?;
        let cur = self.rev(&format!("{REF_PREFIX}{session}")).ok_or("sessao sem fotos")?;
        let mut c = self.git();
        c.args(["merge-tree", "--write-tree", "--name-only", &format!("--merge-base={to}"), &cur, from]);
        let out = c.output().map_err(|e| format!("git: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        match out.status.code() {
            Some(0) => {}
            Some(1) => {
                let files: Vec<&str> = text.lines().skip(1).take_while(|l| !l.is_empty()).collect();
                return Err(format!("o que veio depois mexeu nos mesmos trechos ({}); nada mudou", files.join(", ")));
            }
            _ => return Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        }
        let tree = text.lines().next().unwrap_or("").trim().to_string();
        let cur_tree = self.rev(&format!("{cur}^{{tree}}")).ok_or("foto sem arvore")?;
        self.write_tree_to_disk(&tree, &cur_tree)?;
        self.snapshot(session, &[why.to_string()], json!({"event": "rewind"}), MAX_FILE)?;
        Ok(())
    }

    pub fn diffstat(&self, from: &str, to: &str) -> String {
        let mut c = self.git();
        c.args(["diff", "--shortstat", "--no-renames", from, to]);
        let s = run(c).unwrap_or_default();
        crate::timeline::short_stat(&s)
    }

    pub fn files(&self, from: &str, to: &str) -> Vec<String> {
        let mut c = self.git();
        c.args(["diff", "--name-status", "--no-renames", from, to]);
        run(c).unwrap_or_default().lines().map(|l| l.replace('\t', " ")).collect()
    }

    /// Mantem as `KEEP_SESSIONS` sessoes mais recentes.
    fn prune(&self) {
        for (s, _) in self.sessions().into_iter().skip(KEEP_SESSIONS) {
            let mut c = self.git();
            c.args(["update-ref", "-d", &format!("{REF_PREFIX}{s}")]);
            let _ = run(c);
            let _ = std::fs::remove_file(self.pending_file(&s));
        }
    }
}

pub struct Step {
    pub commit: String,
    pub tree: String,
    pub at: u64,
    pub meta: Value,
}

impl Step {
    pub fn labels(&self) -> Vec<String> {
        self.meta["labels"].as_array().into_iter().flatten().filter_map(|l| l.as_str().map(String::from)).collect()
    }
}

/// Rotulos de um passo: (pedidos feitos no meio, ferramentas em uma linha).
pub fn split_labels(labels: &[String]) -> (Vec<String>, String) {
    let asks: Vec<String> = labels.iter().filter(|l| l.starts_with("pedido:")).cloned().collect();
    let tools: Vec<&str> = labels.iter().filter(|l| !l.starts_with("pedido:")).map(|s| s.as_str()).collect();
    let line = if tools.is_empty() { "(durante o pedido)".to_string() } else { tools.join(" · ") };
    (asks, line)
}

/// "3 files changed, 10 insertions(+), 2 deletions(-)" -> "3 arq +10 -2".
pub fn short_stat(s: &str) -> String {
    let num = |w: &str| s.split(',').find(|p| p.contains(w)).and_then(|p| p.split_whitespace().next()).unwrap_or("0").to_string();
    if s.trim().is_empty() { return "sem mudanca".into(); }
    format!("{} arq +{} -{}", num("file"), num("insertion"), num("deletion"))
}

/// Nome seguro para ref (o id da sessao vem do agente).
pub fn clean_session(s: &str) -> String {
    let c: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(80).collect();
    if c.is_empty() { "sem-sessao".into() } else { c }
}

/// Chamado pelo `duck hook` em cada evento. Rapido e silencioso: erro nao
/// atrapalha o agente (o hook nunca falha por causa da linha do tempo).
/// Os agentes mandam caminho absoluto (Edit(/home/u/app/src/x.rs)): no
/// rotulo, o caminho fica relativo ao repositorio (Edit(src/x.rs)).
pub fn relative_label(top: &Path, label: &str) -> String {
    let t = top.to_string_lossy().replace('\\', "/");
    let t = t.trim_end_matches('/');
    let mut out = label.replace('\\', "/").replace(&format!("{t}/"), "");
    // No Windows o git da "C:/x" e o agente pode mandar "c:\x".
    if cfg!(windows) {
        let lower = out.to_lowercase();
        let pre = format!("{}/", t.to_lowercase());
        while let Some(i) = lower.find(&pre) { out.replace_range(i..i + pre.len(), ""); if out.to_lowercase().find(&pre).is_none() { break; } }
    }
    // Sem caminho nenhum para trocar, mantem as barras como vieram.
    if out == label.replace('\\', "/") && !label.contains(&*t) { return label.to_string(); }
    out
}

pub fn on_event(agent: &str, ev: &Value, label: Option<String>) {
    let name = ev["hook_event_name"].as_str().unwrap_or("").to_ascii_lowercase();
    let kind = match name.as_str() {
        "sessionstart" | "agentspawn" => "start",
        "userpromptsubmit" | "beforeagent" => "prompt",
        "pretooluse" | "beforetool" => "tool",
        "stop" | "afteragent" => "stop",
        _ => return,
    };
    let Some(cwd) = ev["cwd"].as_str().map(String::from).or_else(|| std::env::current_dir().ok().map(|d| d.to_string_lossy().to_string())) else { return };
    let Some(repo) = Repo::at(&cwd) else { return };
    if repo.off_reason().is_some() { return; }
    let session = clean_session(ev["session_id"].as_str().unwrap_or(""));
    let t0 = Instant::now();
    // O que rodou desde a foto anterior: as ferramentas guardadas. Sem
    // nenhuma (pedido ou inicio), a mudanca foi fora do agente.
    let mut labels = repo.take_pending(&session);
    if labels.is_empty() {
        labels.push(if repo.rev(&format!("{REF_PREFIX}{session}")).is_none() { "início".into() } else { "fora do agente (você ou outro programa)".into() });
    }
    let meta = json!({"agent": agent, "event": name, "pane": crate::proto::env("PANE")});
    let res = repo.snapshot(&session, &labels, meta, MAX_FILE);
    if res.is_err() || res.as_ref().is_ok_and(|r| r.is_none()) {
        // Nada gravado: as ferramentas continuam pendentes (vao na proxima foto).
        for l in labels.iter().filter(|l| !l.starts_with("início") && !l.starts_with("fora do agente")) { repo.add_pending(&session, l); }
    }
    // A acao que vai rodar agora entra na proxima foto.
    if let Some(l) = label.filter(|_| kind == "tool" || kind == "prompt") { repo.add_pending(&session, &relative_label(&repo.top, &l)); }
    if t0.elapsed() > SLOW {
        let _ = std::fs::write(repo.git_dir.join("duck-timeline.off"),
            format!("foto levou {:.1}s (repositorio grande): linha do tempo desligada aqui. Apague este arquivo para religar.\n", t0.elapsed().as_secs_f32()));
    }
    if kind == "start" { repo.prune(); }
}

fn ago(t: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let d = now.saturating_sub(t);
    match d { 0..=59 => format!("{d}s"), 60..=3599 => format!("{}min", d / 60), 3600..=86399 => format!("{}h", d / 3600), _ => format!("{}d", d / 86400) }
}

fn pick_session(repo: &Repo, args: &[String]) -> Result<String, String> {
    if let Some(i) = args.iter().position(|a| a == "--session") {
        return args.get(i + 1).map(|s| clean_session(s)).ok_or_else(|| "falta o id depois de --session".into());
    }
    repo.sessions().into_iter().next().map(|s| s.0).ok_or_else(|| "nenhuma linha do tempo neste repositorio (os hooks do Duck estao nos agentes? duck doctor)".into())
}

/// `duck timeline [--session S] [--sessions] [--json]`
pub fn cli_list(args: &[String]) -> i32 {
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
    let Some(repo) = Repo::at(&cwd) else { eprintln!("nao e um repositorio git"); return 1 };
    if let Some(r) = repo.off_reason() { eprintln!("linha do tempo desligada aqui: {}", r.trim()); }
    if args.iter().any(|a| a == "--sessions") {
        for (s, t) in repo.sessions() { println!("{s}  (ha {})", ago(t)); }
        return 0;
    }
    let session = match pick_session(&repo, args) { Ok(s) => s, Err(e) => { eprintln!("{e}"); return 1 } };
    let steps = repo.steps(&session);
    if args.iter().any(|a| a == "--json") {
        let v: Vec<Value> = steps.iter().enumerate().map(|(i, s)| json!({"step": i, "commit": s.commit, "at": s.at, "labels": s.labels(),
            "stat": if i == 0 { String::new() } else { repo.diffstat(&steps[i - 1].commit, &s.commit) }})).collect();
        println!("{}", serde_json::to_string_pretty(&json!({"session": session, "steps": v})).unwrap_or_default());
        return 0;
    }
    println!("sessao {session} ({} passos)", steps.len().saturating_sub(1));
    for (i, s) in steps.iter().enumerate() {
        let stat = if i == 0 { "ponto de partida".to_string() } else { repo.diffstat(&steps[i - 1].commit, &s.commit) };
        let (asks, tools) = split_labels(&s.labels());
        for a in asks { println!("      ── {}", a.chars().take(100).collect::<String>()); }
        println!("{i:>4}  ha {:<6} {:<22} {}", ago(s.at), stat, tools.chars().take(110).collect::<String>());
    }
    println!("\nduck rewind N: volta a pasta para depois do passo N · duck rewind --undo N: desfaz so o passo N");
    0
}

/// `duck rewind [--undo] N [--session S]`
pub fn cli_rewind(args: &[String]) -> i32 {
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
    let Some(repo) = Repo::at(&cwd) else { eprintln!("nao e um repositorio git"); return 1 };
    let session = match pick_session(&repo, args) { Ok(s) => s, Err(e) => { eprintln!("{e}"); return 1 } };
    let skip: Option<usize> = args.iter().position(|a| a == "--session").map(|i| i + 1);
    let Some(n) = args.iter().enumerate().filter(|(i, _)| Some(*i) != skip).find_map(|(_, a)| a.parse::<usize>().ok()) else {
        eprintln!("uso: duck rewind [--undo] N [--session S]  (os numeros: duck timeline)");
        return 2;
    };
    let steps = repo.steps(&session);
    let Some(target) = steps.get(n) else { eprintln!("passo {n} nao existe (0 a {})", steps.len().saturating_sub(1)); return 1 };
    let res = if args.iter().any(|a| a == "--undo") {
        if n == 0 { eprintln!("o passo 0 e o ponto de partida: use duck rewind 0"); return 1; }
        repo.undo(&session, &steps[n - 1].commit, &target.commit, &format!("desfazer o passo {n}")).map(|_| format!("passo {n} desfeito"))
    } else {
        repo.restore(&session, &target.commit, &format!("voltar ao passo {n}"))
            .map(|(m, d)| format!("pasta como depois do passo {n}: {m} arquivo(s) voltaram, {d} apagado(s)"))
    };
    match res {
        Ok(msg) => {
            // O estado de antes e o penultimo passo agora.
            let n = repo.steps(&session).len().saturating_sub(2);
            println!("{msg}\nPara desfazer isto: duck rewind {n}");
            0
        }
        Err(e) => { eprintln!("{e}"); 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let st = Command::new("git").arg("-C").arg(dir).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
        assert!(st.success(), "git {args:?}");
    }

    fn repo_tmp(name: &str) -> (PathBuf, Repo) {
        let d = std::env::temp_dir().join(format!("duck-tl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        sh(&d, &["init", "-q", "-b", "main"]);
        std::fs::write(d.join("a.txt"), "um\n").unwrap();
        std::fs::write(d.join(".gitignore"), "build/\n").unwrap();
        sh(&d, &["add", "-A"]);
        sh(&d, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "base"]);
        let r = Repo::at(&d.to_string_lossy()).unwrap();
        (d, r)
    }

    fn snap(r: &Repo, label: &str) -> Option<String> { r.snapshot("s1", &[label.into()], json!({}), MAX_FILE).unwrap() }

    #[test]
    fn foto_volta_e_desfaz_sem_mexer_no_git_do_usuario() {
        let (d, r) = repo_tmp("volta");
        let head = r.rev("HEAD").unwrap();
        assert!(snap(&r, "início").is_some());
        assert!(snap(&r, "nada mudou").is_none(), "sem mudanca nao grava");
        // Passo 1: edita e cria (como faria um sed -i e um script).
        std::fs::write(d.join("a.txt"), "dois\n").unwrap();
        std::fs::write(d.join("novo.txt"), "x\n").unwrap();
        std::fs::create_dir_all(d.join("build")).unwrap();
        std::fs::write(d.join("build/lixo.o"), "ignorado").unwrap();
        assert!(snap(&r, "Bash(sed -i ...)").is_some());
        // Passo 2: apaga.
        std::fs::remove_file(d.join("a.txt")).unwrap();
        assert!(snap(&r, "Bash(rm a.txt)").is_some());
        let steps = r.steps("s1");
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[2].labels(), vec!["Bash(rm a.txt)"]);
        // O ignorado nao entrou na foto.
        assert!(!r.files(&steps[0].commit, &steps[1].commit).iter().any(|f| f.contains("build/")));
        // Volta ao ponto de partida: a.txt volta como era, novo.txt sai, o ignorado fica.
        let (back, gone) = r.restore("s1", &steps[0].commit, "voltar ao passo 0").unwrap();
        assert_eq!((back, gone), (1, 1));
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "um\n");
        assert!(!d.join("novo.txt").exists());
        assert!(d.join("build/lixo.o").exists());
        // Git do usuario intacto: HEAD igual, nada no staging.
        assert_eq!(r.rev("HEAD").unwrap(), head);
        let mut c = r.git(); c.args(["diff", "--cached", "--name-only"]);
        assert_eq!(run(c).unwrap().trim(), "");
        // Voltar tambem se desfaz: o penultimo passo e o estado de antes de
        // voltar (sem mudanca desde a ultima foto, a "antes" nao vira passo novo).
        let steps = r.steps("s1");
        assert_eq!(steps.last().unwrap().labels(), vec!["voltar ao passo 0"]);
        let before = steps[steps.len() - 2].commit.clone();
        r.restore("s1", &before, "refazer").unwrap();
        assert!(!d.join("a.txt").exists());
        assert!(d.join("novo.txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn volta_os_bytes_exatos_sem_conversao_nem_filtro() {
        // eol=crlf e um filtro (como o do Git LFS) no .gitattributes: a foto
        // nao pode converter nem rodar filtro, e voltar devolve os bytes exatos.
        let (d, r) = repo_tmp("bytes");
        std::fs::write(d.join(".gitattributes"), "*.txt text eol=crlf\n*.dat filter=marca\n").unwrap();
        sh(&d, &["config", "filter.marca.clean", "sh -c 'touch rodou-filtro; cat'"]);
        snap(&r, "início");
        std::fs::write(d.join("lf.txt"), "um\ndois\n").unwrap();
        std::fs::write(d.join("misto.txt"), "a\r\nb\n").unwrap();
        std::fs::write(d.join("x.dat"), "dados").unwrap();
        snap(&r, "Write");
        std::fs::remove_file(d.join("lf.txt")).unwrap();
        std::fs::write(d.join("misto.txt"), "mudou").unwrap();
        snap(&r, "Bash(rm)");
        let s = r.steps("s1");
        r.restore("s1", &s[1].commit, "voltar ao passo 1").unwrap();
        assert_eq!(std::fs::read(d.join("lf.txt")).unwrap(), b"um\ndois\n");
        assert_eq!(std::fs::read(d.join("misto.txt")).unwrap(), b"a\r\nb\n");
        assert!(!d.join("rodou-filtro").exists(), "o filtro do repositorio nao roda na foto");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn desfaz_so_um_passo_no_meio() {
        let (d, r) = repo_tmp("undo");
        snap(&r, "início");
        std::fs::write(d.join("b.txt"), "b\n").unwrap();
        snap(&r, "Write(b.txt)");
        std::fs::write(d.join("c.txt"), "c\n").unwrap();
        snap(&r, "Write(c.txt)");
        let s = r.steps("s1");
        r.undo("s1", &s[0].commit, &s[1].commit, "desfazer o passo 1").unwrap();
        assert!(!d.join("b.txt").exists(), "o passo 1 saiu");
        assert!(d.join("c.txt").exists(), "o passo 2 ficou");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn desfazer_com_conflito_nao_mexe_em_nada() {
        let (d, r) = repo_tmp("conflito");
        snap(&r, "início");
        std::fs::write(d.join("a.txt"), "dois\n").unwrap();
        snap(&r, "Edit(a.txt)");
        std::fs::write(d.join("a.txt"), "tres\n").unwrap();
        snap(&r, "Edit(a.txt) de novo");
        let s = r.steps("s1");
        let e = r.undo("s1", &s[0].commit, &s[1].commit, "desfazer o passo 1").unwrap_err();
        assert!(e.contains("a.txt"), "{e}");
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "tres\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bifurca_a_partir_de_um_passo() {
        let (d, r) = repo_tmp("fork");
        snap(&r, "início");
        std::fs::write(d.join("a.txt"), "do passo 1\n").unwrap();
        std::fs::write(d.join("n.txt"), "novo\n").unwrap();
        snap(&r, "Edit");
        std::fs::write(d.join("a.txt"), "do passo 2\n").unwrap();
        snap(&r, "Edit de novo");
        let s = r.steps("s1");
        let head = s[1].meta["head"].as_str().unwrap().to_string();
        let wt = d.with_file_name(format!("{}-fork", d.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_dir_all(&wt);
        sh(&d, &["worktree", "add", "-q", "-b", "fork/p1", &wt.to_string_lossy(), &head]);
        let f = Repo::at(&wt.to_string_lossy()).unwrap();
        f.checkout_snapshot(&s[1].commit).unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "do passo 1\n");
        assert!(wt.join("n.txt").exists());
        // O original segue no passo 2.
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "do passo 2\n");
        sh(&d, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotulo_com_caminho_relativo_ao_repositorio() {
        let top = Path::new("/home/u/app");
        assert_eq!(relative_label(top, "Edit(/home/u/app/src/x.rs)"), "Edit(src/x.rs)");
        assert_eq!(relative_label(top, "Bash(cd /home/u/app/web && npm test)"), "Bash(cd web && npm test)");
        assert_eq!(relative_label(top, "Read(/etc/hosts)"), "Read(/etc/hosts)");
        assert_eq!(relative_label(top, "Bash(printf 'a\\tb')"), "Bash(printf 'a\\tb')");
        assert_eq!(relative_label(top, "Edit(/home/u/app-2/x.rs)"), "Edit(/home/u/app-2/x.rs)");
    }

    #[test]
    fn arquivo_grande_nao_rastreado_fica_de_fora() {
        let (d, r) = repo_tmp("grande");
        r.snapshot("s1", &["início".into()], json!({}), 10).unwrap();
        std::fs::write(d.join("dump.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(d.join("ok.txt"), "x").unwrap();
        r.snapshot("s1", &["Bash(gera)".into()], json!({}), 10).unwrap();
        let s = r.steps("s1");
        let f = r.files(&s[0].commit, &s[1].commit);
        assert!(f.iter().any(|l| l.ends_with("ok.txt")) && !f.iter().any(|l| l.contains("dump.bin")), "{f:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn eventos_do_hook_rotulam_pelo_que_rodou() {
        let (d, r) = repo_tmp("hook");
        let cwd = d.to_string_lossy().to_string();
        let ev = |name: &str| json!({"hook_event_name": name, "cwd": cwd, "session_id": "abc/../x"});
        on_event("codex", &ev("UserPromptSubmit"), Some("pedido: arruma".into()));
        on_event("codex", &ev("PreToolUse"), Some("Read(a.txt)".into()));
        on_event("codex", &ev("PreToolUse"), Some("Bash(echo > z.txt)".into()));
        std::fs::write(d.join("z.txt"), "z").unwrap();
        on_event("codex", &ev("Stop"), None);
        // Entre turnos, voce mexe.
        std::fs::write(d.join("a.txt"), "mexi\n").unwrap();
        on_event("codex", &ev("UserPromptSubmit"), Some("pedido: outra".into()));
        let s = r.steps("abcx");
        assert_eq!(s.len(), 3, "{:?}", s.iter().map(|x| x.labels()).collect::<Vec<_>>());
        assert_eq!(s[0].labels(), vec!["início"]);
        // A foto do Stop diz o que rodou desde o inicio (o pedido e as ferramentas).
        assert_eq!(s[1].labels(), vec!["pedido: arruma", "Read(a.txt)", "Bash(echo > z.txt)"]);
        assert_eq!(s[2].labels(), vec!["fora do agente (você ou outro programa)"]);
        assert_eq!(s[1].meta["agent"], "codex");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stat_e_sessao() {
        assert_eq!(short_stat(" 3 files changed, 10 insertions(+), 2 deletions(-)\n"), "3 arq +10 -2");
        assert_eq!(short_stat(" 1 file changed, 1 deletion(-)\n"), "1 arq +0 -1");
        assert_eq!(clean_session("a/../b c"), "abc");
    }
}
