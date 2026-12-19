//! Melhor de N: a mesma tarefa para N agentes, cada um na sua worktree (e
//! com a sua porta), lado a lado num workspace. Com verificacao, cada um
//! entra no loop ate passar. Depois a tela de comparacao mostra, por
//! candidato, o loop, o estado do agente e o tamanho da mudanca; escolher
//! um faz commit do que ficou solto, mescla na branch base e remove as
//! outras worktrees.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{git, worktree_port, Gui, Item, Overlay, WorktreeCfg};
use crate::proto::Conn;

#[derive(Serialize, Deserialize, Clone, Default)]
pub(super) struct Run {
    pub task: String,
    pub check: String,
    /// Repo principal e a branch onde o vencedor entra.
    pub main: String,
    pub base: String,
    pub workspace: String,
    pub at: u64,
    pub entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub(super) struct Entry { pub pane: u64, pub branch: String, pub dir: String, pub port: u16 }

fn runs_file() -> std::path::PathBuf { crate::proto::data_dir().join("best-of.json") }

pub(super) fn load_runs() -> Vec<Run> {
    std::fs::read(runs_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_runs(v: &[Run]) {
    let keep: Vec<&Run> = v.iter().rev().take(10).rev().collect();
    if let Ok(b) = serde_json::to_vec_pretty(&keep) { let _ = std::fs::write(runs_file(), b); }
}

/// "3 cargo test" -> (3, "cargo test"); "" -> (2, ""); "cargo test" -> (2, "cargo test").
pub(super) fn parse_spec(spec: &str) -> (usize, String) {
    let spec = spec.trim();
    match spec.split_once(' ').map(|(a, b)| (a.parse::<usize>(), b)) {
        Some((Ok(n), rest)) => (n.clamp(2, 6), rest.trim().to_string()),
        _ => match spec.parse::<usize>() { Ok(n) => (n.clamp(2, 6), String::new()), Err(_) => (2, spec.to_string()) },
    }
}

impl Gui {
    /// Cria a worktree `<repo>-<branch>` com a branch nova a partir do HEAD
    /// do repo do pane ativo: (pasta, linha que sobe o agente, porta, copiados).
    pub(super) fn make_worktree(&self, cwd: &str, profile: usize, branch: &str) -> Result<(String, String, u16, usize, std::path::PathBuf), String> {
        self.make_worktree_at(cwd, profile, branch, None)
    }

    /// Igual, com a branch nova saindo de `start` (um commit) em vez do HEAD.
    pub(super) fn make_worktree_at(&self, cwd: &str, profile: usize, branch: &str, start: Option<&str>) -> Result<(String, String, u16, usize, std::path::PathBuf), String> {
        let top = git(cwd, &["rev-parse", "--show-toplevel"]).ok_or("O pane ativo nao esta num repositorio git")?;
        let top = std::path::PathBuf::from(top.trim());
        let name = top.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "repo".into());
        let dest = top.with_file_name(format!("{name}-{}", branch.replace('/', "-")));
        let dest_s = dest.to_string_lossy().to_string();
        let mut args = vec!["worktree", "add", "-b", branch, &dest_s];
        if let Some(s) = start { args.push(s); }
        if git(&top.to_string_lossy(), &args).is_none() {
            return Err(format!("git worktree add falhou (a branch {branch} ja existe?)"));
        }
        let cmd = self.cfg.agent_profiles.get(profile).map(|p| p.cmd.clone()).unwrap_or_else(|| "claude".into());
        let port = worktree_port(&dest_s);
        let wt = WorktreeCfg::load(&top);
        let copied = wt.copy_into(&top, &dest);
        Ok((dest_s, wt.command(port, &cmd), port, copied, top))
    }

    pub(super) fn best_prompt(&mut self) {
        self.overlay = Some(Overlay::prompt("Melhor de N: a tarefa (vai igual para todos os agentes)", "", "best_task", vec![]));
    }

    pub(super) fn best_task(&mut self, task: String) {
        if task.trim().is_empty() { return; }
        self.overlay = Some(Overlay::prompt("Quantos agentes e o comando que verifica (ex.: 3 cargo test; so o numero = sem verificacao)", "3", "best_go", vec![json!(task)]));
    }

    pub(super) fn best_start(&mut self, task: String, spec: String) {
        let (n, check) = parse_spec(&spec);
        let cwd = self.active().map(|p| p.cwd.clone()).unwrap_or_default();
        let Some(top) = git(&cwd, &["rev-parse", "--show-toplevel"]) else { return self.flash("O pane ativo nao esta num repositorio git") };
        let main = top.trim().to_string();
        let base = git(&main, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default().trim().to_string();
        let stamp = chrono_stamp();
        let workspace = format!("melhor de {n} · {stamp}");
        let mut run = Run { task: task.clone(), check: check.clone(), main: main.clone(), base, workspace: workspace.clone(), at: now_secs(), entries: vec![] };
        let mut first: Option<u64> = None;
        for i in 0..n {
            let letter = (b'a' + i as u8) as char;
            let branch = format!("best/{stamp}-{letter}");
            let (dir, line, port, _, _) = match self.make_worktree(&cwd, 0, &branch) { Ok(x) => x, Err(e) => { self.flash(&e); break; } };
            let mut req = json!({"cmd": "spawn", "cwd": dir, "type": line, "focus": false, "title": format!("⎇ {letter}")});
            match first {
                None => { req["where"] = json!("tab"); req["workspace"] = json!(workspace); }
                Some(p) => { req["where"] = json!("right"); req["pane"] = json!(p); }
            }
            match self.call(req) {
                Ok(v) => {
                    let pane = v["pane"].as_u64().unwrap_or(0);
                    first.get_or_insert(pane);
                    run.entries.push(Entry { pane, branch, dir, port });
                }
                Err(e) => { self.flash(&e); break; }
            }
        }
        if run.entries.is_empty() { return; }
        self.cmd(json!({"cmd": "workspace", "name": workspace}));
        let mut runs = load_runs();
        runs.push(run.clone());
        save_runs(&runs);
        // Entrega a tarefa quando cada agente subir (fora da thread da janela).
        std::thread::spawn(move || deliver(run));
        self.flash(&format!("Melhor de {n}: {} agentes subindo{}; Ctrl+Shift+P → \"comparar\" quando terminarem",
            n, if check.is_empty() { String::new() } else { format!(", cada um em loop ate `{check}` passar") }));
    }

    /// Placar da ultima rodada: verificacao, tamanho da mudanca, tempo e
    /// tokens de cada um, do melhor para o pior (★ no primeiro).
    pub(super) fn best_compare(&mut self) {
        let Some(run) = load_runs().pop() else { return self.flash("Nenhuma rodada de melhor de N (Agentes: melhor de N)") };
        let states = self.call(json!({"cmd": "list"})).unwrap_or_default();
        let loops = self.call(json!({"cmd": "loops"})).unwrap_or_default();
        let log = crate::report::log_text();
        let mut rows = Vec::new();
        for (i, e) in run.entries.iter().enumerate() {
            let letter = (b'a' + i as u8) as char;
            let state = find_agent_state(&states, e.pane);
            let lp = loops["loops"].as_array().into_iter().flatten().find(|l| l["pane"].as_u64() == Some(e.pane));
            let phase = lp.map(|l| l["phase"].as_str().unwrap_or("").to_string()).unwrap_or_default();
            let iter = lp.and_then(|l| l["iter"].as_u64()).unwrap_or(0);
            let check = match phase.as_str() {
                "passed" => format!("✓ passou ({iter}ª)"),
                "failed" => format!("✗ falhou {iter}x"),
                "stopped" => "loop parado".to_string(),
                "" => if run.check.is_empty() { "sem verificação".into() } else { "verificação não começou".into() },
                _ => format!("⟳ volta {}/{}", iter + 1, lp.map(|l| l["max"].clone()).unwrap_or_default()),
            };
            // Mudanca contra o commit de partida (commits + o que esta solto).
            let from = git(&e.dir, &["merge-base", &run.base, "HEAD"]).map(|s| s.trim().to_string()).unwrap_or_else(|| run.base.clone());
            let stat_raw = git(&e.dir, &["diff", "--shortstat", &from]).unwrap_or_default();
            // Arquivo novo sem git add (o comum num agente) tambem e mudanca:
            // entra nos arquivos e nas linhas.
            let new_files: Vec<String> = git(&e.dir, &["ls-files", "--others", "--exclude-standard"]).unwrap_or_default().lines().map(String::from).collect();
            let new_lines: u64 = new_files.iter().map(|f| count_lines(&std::path::Path::new(&e.dir).join(f))).sum();
            let (files, ins, del) = stat_nums(&stat_raw);
            let (files, ins) = (files + new_files.len() as u64, ins + new_lines);
            let lines = ins + del;
            let (secs, tokens, _) = crate::report::usage_in(&log, &e.dir, run.at);
            let st = match state.as_str() { "working" => "trabalhando", "blocked" => "pede aprovação", "done" => "terminou", "idle" => "parado", "" => "sem agente", s => s };
            // Ordem: passou > em andamento/sem verificacao > falhou; depois a
            // menor mudanca (que nao seja vazia), o menor tempo, menos tokens.
            let rank = match phase.as_str() { "passed" => 0, "failed" | "stopped" => 2, _ => 1 };
            let empty = files == 0;
            let key = (rank, empty, lines, secs, tokens);
            let mut cols = vec![check, if empty { "sem mudança".into() } else { format!("{files} arq +{ins} −{del}") }];
            if !new_files.is_empty() { cols.push(format!("{} novo(s)", new_files.len())); }
            if secs > 0 { cols.push(crate::report::fmt_secs(secs)); }
            if tokens > 0 { cols.push(format!("{} tokens", crate::report::fmt_tokens(tokens))); }
            rows.push((key, letter, i, cols.join(" · "), format!("{st} · {} · porta {}", e.branch, e.port)));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let best = rows.first().map(|r| r.0).filter(|k| k.0 < 2 && !k.1);
        let items = rows.into_iter().map(|(k, letter, i, label, hint)| {
            let mark = if Some(k) == best { "★" } else { " " };
            Item::new(format!("{mark} {letter}: {label}"), hint, "best_pick", vec![json!(i)])
        }).collect();
        let check = if run.check.is_empty() { String::new() } else { format!(" · verificação: {}", run.check) };
        let title = format!("Placar: {}{check} (Enter: diff, abrir ou escolher)", run.task.chars().take(50).collect::<String>());
        self.overlay = Some(Overlay::list(&title, items));
    }

    pub(super) fn best_pick(&mut self, i: usize) {
        let Some(run) = load_runs().pop() else { return };
        let Some(e) = run.entries.get(i).cloned() else { return };
        let ps = |c: String| json!(["pwsh", "-NoLogo", "-NoProfile", "-NoExit", "-Command", c]);
        let dir = &e.dir;
        let base = &run.base;
        let main = &run.main;
        let msg = run.task.replace('\'', "''").chars().take(70).collect::<String>();
        // Escolher: commit do que ficou solto, merge na base, remove as outras.
        let mut losers = String::new();
        for o in run.entries.iter().filter(|o| o.pane != e.pane) {
            losers.push_str(&format!("git -C '{main}' worktree remove --force '{}'; git -C '{main}' branch -D {}; ", o.dir, o.branch));
        }
        let pick = format!("Start-Sleep 2; Set-Location '{dir}'; git add -A; if (git status --porcelain) {{ git commit -m 'melhor de N: {msg}' }}; \
            git -C '{main}' merge --no-ff {} -m 'Melhor de N: {msg}'; if ($LASTEXITCODE -eq 0) {{ {losers}'Pronto: {} mesclada em {base}. A worktree dela continua (Git: finalizar worktree remove).' }}",
            e.branch, e.branch);
        let items = vec![
            Item::new("Ver o diff contra a base", "flutuante", "popup",
                vec![ps(format!("git -C '{dir}' -c color.ui=always --no-pager diff --stat {base}; git -C '{dir}' -c color.ui=always --no-pager diff {base}"))]),
            Item::new("Ir para o pane deste agente", "", "focus_pane", vec![json!(e.pane)]),
            Item::new(format!("Escolher este: commit, mesclar em {base} e remover os outros"), main.clone(), "best_choose", vec![json!(i), ps(pick)]),
            Item::new("Cancelar", "Esc", "", vec![]),
        ];
        self.overlay = Some(Overlay::dialog(&format!("{} ({})", e.branch, e.dir), items));
    }

    pub(super) fn best_choose(&mut self, i: usize, argv: Value) {
        let Some(run) = load_runs().pop() else { return };
        // Os panes dos outros fecham (as worktrees deles vao embora no script).
        for (k, o) in run.entries.iter().enumerate() { if k != i { self.cmd(json!({"cmd": "close", "pane": o.pane})); } }
        self.builtin("popup", &[argv]);
    }
}

fn find_agent_state(list: &Value, pane: u64) -> String {
    for w in list["workspaces"].as_array().into_iter().flatten() {
        for t in w["tabs"].as_array().into_iter().flatten() {
            for p in t["panes"].as_array().into_iter().flatten() {
                if p["id"].as_u64() == Some(pane) { return p["agent"]["state"].as_str().unwrap_or("").to_string(); }
            }
        }
    }
    String::new()
}

/// (arquivos, inseridas, apagadas) de um --shortstat.
fn stat_nums(s: &str) -> (u64, u64, u64) {
    let num = |k: &str| s.split(',').find(|p| p.contains(k)).and_then(|p| p.split_whitespace().next()?.parse().ok()).unwrap_or(0);
    (num("file"), num("insertion"), num("deletion"))
}

/// Linhas de um arquivo novo (ate 4 MB; binario conta 0).
fn count_lines(p: &std::path::Path) -> u64 {
    match std::fs::metadata(p) { Ok(m) if m.is_file() && m.len() <= 4 << 20 => {} _ => return 0 }
    let Ok(b) = std::fs::read(p) else { return 0 };
    if b.contains(&0) { return 0; }
    let n = b.iter().filter(|&&c| c == b'\n').count() as u64;
    n + u64::from(!b.is_empty() && !b.ends_with(b"\n"))
}


fn now_secs() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

/// MMDD-HHMM local (nome curto e unico o bastante para a branch).
fn chrono_stamp() -> String {
    let out = std::process::Command::new("pwsh").args(["-NoProfile", "-Command", "Get-Date -Format MMdd-HHmm"]).output();
    out.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| s.len() == 9)
        .unwrap_or_else(|| format!("{}", now_secs() % 1_000_000))
}

/// Espera cada agente subir e entrega a tarefa (em loop, se tem verificacao).
fn deliver(run: Run) {
    let Ok(mut c) = Conn::connect() else { return };
    for e in &run.entries {
        let start = std::time::Instant::now();
        loop {
            let req = if run.check.is_empty() {
                // Sem verificacao: recado (entregue quando o agente estiver parado).
                let st = c.call(json!({"cmd": "list"})).map(|l| find_agent_state(&l, e.pane)).unwrap_or_default();
                if st.is_empty() { None } else { Some(json!({"cmd": "queue", "pane": e.pane, "text": run.task})) }
            } else {
                Some(json!({"cmd": "loop-start", "pane": e.pane, "check": run.check, "max": 5, "task": run.task}))
            };
            if let Some(r) = req {
                if c.call(r).is_ok() { break; }
            }
            if start.elapsed() > std::time::Duration::from_secs(60) { break; }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spec_e_stat() {
        assert_eq!(parse_spec("3 cargo test"), (3, "cargo test".into()));
        assert_eq!(parse_spec("4"), (4, String::new()));
        assert_eq!(parse_spec(""), (2, String::new()));
        assert_eq!(parse_spec("npm test"), (2, "npm test".into()));
        assert_eq!(parse_spec("9 x"), (6, "x".into()));
        assert_eq!(stat_nums(" 1 file changed, 1 deletion(-)"), (1, 0, 1));
        assert_eq!(stat_nums(" 3 files changed, 40 insertions(+), 2 deletions(-)\n"), (3, 40, 2));
        assert_eq!(stat_nums(""), (0, 0, 0));
    }
}
