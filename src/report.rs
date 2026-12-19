//! Tempo e tokens dos agentes por projeto.
//!
//! O server grava uma linha por turno de agente em `<dados>/agent-turns.jsonl`
//! (ver `server::set_state`): quanto tempo ele ficou de fato trabalhando (o
//! tempo esperando voce nao conta), em que pasta, qual sessao e os tokens da
//! sessao ate ali. Aqui isso vira o relatorio: por repositorio, esta semana
//! contra a anterior. `duck report` e a paleta ("Relatorio dos agentes").

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn turns_file() -> PathBuf { crate::proto::data_dir().join("agent-turns.jsonl") }

/// Acrescenta um turno. Passando de 8 MB o arquivo vira `.1` (o anterior sai).
pub fn log_turn(rec: &Value) {
    let f = turns_file();
    if std::fs::metadata(&f).is_ok_and(|m| m.len() > 8 << 20) {
        let _ = std::fs::rename(&f, f.with_extension("jsonl.1"));
    }
    use std::io::Write;
    if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(&f) {
        let _ = writeln!(out, "{rec}");
    }
}

/// Projeto de uma pasta: a raiz do repositorio git (sobe ate achar .git), ou
/// a propria pasta. Sem rodar git: o relatorio passa por milhares de linhas.
pub fn project_of(cwd: &str, cache: &mut BTreeMap<String, String>) -> String {
    if let Some(p) = cache.get(cwd) { return p.clone(); }
    let mut dir = Path::new(cwd);
    let found = loop {
        if dir.join(".git").exists() { break Some(dir.to_string_lossy().to_string()); }
        match dir.parent() { Some(p) if p != dir => dir = p, _ => break None };
    };
    let p = found.unwrap_or_else(|| cwd.to_string());
    cache.insert(cwd.to_string(), p.clone());
    p
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Row {
    pub project: String,
    pub secs: u64,
    pub turns: u64,
    pub tokens: u64,
    pub prev_secs: u64,
    pub prev_tokens: u64,
    pub agents: Vec<String>,
}

/// Agrega os turnos: `now` e o fim da janela; a semana atual sao os 7 dias
/// antes dele e a anterior os 7 antes desses. Os tokens vem acumulados por
/// sessao: o gasto numa janela e o maximo nela menos o ultimo valor visto
/// antes dela (0 se a sessao comecou dentro).
pub fn aggregate(lines: &str, now: u64, project: &mut dyn FnMut(&str) -> String) -> Vec<Row> {
    const WEEK: u64 = 7 * 86_400;
    let (cur, prev) = (now.saturating_sub(WEEK), now.saturating_sub(2 * WEEK));
    let mut rows: BTreeMap<String, Row> = BTreeMap::new();
    // (sessao) -> (projeto, base antes de prev, max em prev, max em cur)
    let mut sess: BTreeMap<String, (String, u64, u64, u64)> = BTreeMap::new();
    for l in lines.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        let at = v["at"].as_u64().unwrap_or(0);
        if at > now { continue; }
        let proj = project(v["cwd"].as_str().unwrap_or(""));
        let secs = v["secs"].as_u64().unwrap_or(0);
        let agent = v["agent"].as_str().unwrap_or("").to_string();
        if at >= prev {
            let r = rows.entry(proj.clone()).or_insert_with(|| Row { project: proj.clone(), ..Default::default() });
            if at >= cur {
                r.secs += secs;
                r.turns += 1;
                if !agent.is_empty() && !r.agents.contains(&agent) { r.agents.push(agent); }
            } else {
                r.prev_secs += secs;
            }
        }
        if let (Some(s), Some(t)) = (v["session"].as_str().filter(|s| !s.is_empty()), v["tokens"].as_u64()) {
            let e = sess.entry(s.to_string()).or_insert((proj, 0, 0, 0));
            if at < prev { e.1 = e.1.max(t); } else if at < cur { e.2 = e.2.max(t); } else { e.3 = e.3.max(t); }
        }
    }
    for (proj, base, p, c) in sess.into_values() {
        let Some(r) = rows.get_mut(&proj) else { continue };
        let before_cur = p.max(base);
        if p > 0 { r.prev_tokens += p.saturating_sub(base); }
        if c > 0 { r.tokens += c.saturating_sub(before_cur); }
    }
    let mut v: Vec<Row> = rows.into_values().filter(|r| r.secs + r.prev_secs > 0 || r.tokens > 0).collect();
    v.sort_by(|a, b| b.secs.cmp(&a.secs).then(b.tokens.cmp(&a.tokens)));
    v
}

/// Uso dos agentes numa pasta (e subpastas) desde `since`:
/// (segundos trabalhando, tokens, turnos). Usado no placar do melhor de N.
pub fn usage_in(lines: &str, dir: &str, since: u64) -> (u64, u64, u64) {
    let norm = |s: &str| { let s = s.replace('\\', "/"); let s = s.trim_end_matches('/').to_string(); if cfg!(windows) { s.to_lowercase() } else { s } };
    let dir = norm(dir);
    let inside = |c: &str| { let c = norm(c); c == dir || c.starts_with(&format!("{dir}/")) };
    let (mut secs, mut turns) = (0, 0);
    // sessao -> (ultimo valor antes de since, maximo depois)
    let mut sess: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for l in lines.lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
        if !inside(v["cwd"].as_str().unwrap_or("")) { continue; }
        let at = v["at"].as_u64().unwrap_or(0);
        if at >= since { secs += v["secs"].as_u64().unwrap_or(0); turns += 1; }
        if let (Some(s), Some(t)) = (v["session"].as_str().filter(|s| !s.is_empty()), v["tokens"].as_u64()) {
            let e = sess.entry(s.to_string()).or_default();
            if at < since { e.0 = e.0.max(t); } else { e.1 = e.1.max(t); }
        }
    }
    let tokens = sess.values().filter(|e| e.1 > 0).map(|e| e.1.saturating_sub(e.0)).sum();
    (secs, tokens, turns)
}

/// O texto do log (o arquivo atual e o anterior).
pub fn log_text() -> String {
    let f = turns_file();
    let mut text = std::fs::read_to_string(f.with_extension("jsonl.1")).unwrap_or_default();
    text.push_str(&std::fs::read_to_string(&f).unwrap_or_default());
    text
}

pub fn fmt_secs(s: u64) -> String {
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}min", s / 60),
        _ => format!("{}h{:02}", s / 3600, s / 60 % 60),
    }
}

pub fn fmt_tokens(t: u64) -> String {
    match t {
        0 => "-".into(),
        1..=999 => t.to_string(),
        1_000..=999_999 => format!("{:.0}k", t as f64 / 1e3),
        _ => format!("{:.1}M", t as f64 / 1e6),
    }
}

/// Nome curto do projeto: a ultima pasta.
pub fn short(project: &str) -> String {
    project.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or(project).to_string()
}

pub fn load() -> Vec<Row> {
    let text = log_text();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut cache = BTreeMap::new();
    aggregate(&text, now, &mut |c| project_of(c, &mut cache))
}

/// `duck report [--json]`.
pub fn cli(args: &[String]) -> i32 {
    let rows = load();
    if args.iter().any(|a| a == "--json") {
        let v: Vec<Value> = rows.iter().map(|r| json!({"project": r.project, "secs": r.secs, "turns": r.turns, "tokens": r.tokens,
            "prev_secs": r.prev_secs, "prev_tokens": r.prev_tokens, "agents": r.agents})).collect();
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return 0;
    }
    if rows.is_empty() {
        println!("Nenhum turno de agente registrado nos ultimos 14 dias ({}).", turns_file().display());
        println!("O registro comeca quando um agente com os hooks do Duck trabalha num pane (duck doctor).");
        return 0;
    }
    println!("{:<28} {:>9} {:>7} {:>8}   {:>9} {:>8}   agentes", "projeto (ultimos 7 dias)", "trabalho", "turnos", "tokens", "sem. ant.", "tokens");
    let (mut ts, mut tt, mut tn) = (0, 0, 0);
    for r in &rows {
        println!("{:<28} {:>9} {:>7} {:>8}   {:>9} {:>8}   {}", short(&r.project).chars().take(28).collect::<String>(), fmt_secs(r.secs), r.turns,
            fmt_tokens(r.tokens), if r.prev_secs > 0 { fmt_secs(r.prev_secs) } else { "-".into() }, fmt_tokens(r.prev_tokens), r.agents.join(", "));
        ts += r.secs; tt += r.tokens; tn += r.turns;
    }
    println!("{:<28} {:>9} {:>7} {:>8}", "total", fmt_secs(ts), tn, fmt_tokens(tt));
    println!("\ntrabalho = tempo do agente trabalhando (esperando voce nao conta); tokens: so do Claude Code (transcript).");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrega_por_projeto_e_semana() {
        let now = 30 * 86_400;
        let day = 86_400;
        let l = |at: u64, cwd: &str, s: &str, secs: u64, tok: Option<u64>| {
            let mut v = json!({"at": at, "agent": "claude", "cwd": cwd, "session": s, "secs": secs});
            if let Some(t) = tok { v["tokens"] = json!(t); }
            v.to_string()
        };
        let text = [
            l(now - 20 * day, "/r/a", "s1", 999, Some(100)),      // antes das duas semanas: so base de tokens
            l(now - 10 * day, "/r/a/src", "s1", 60, Some(300)),   // semana anterior
            l(now - 2 * day, "/r/a", "s1", 120, Some(1000)),      // esta semana
            l(now - day, "/r/a", "s2", 30, Some(50)),             // sessao nova
            l(now - day, "/r/b", "x", 3600, None),                // outro agente, sem tokens
            "lixo".to_string(),
        ].join("\n");
        let mut proj = |c: &str| if c.starts_with("/r/a") { "/r/a".to_string() } else { c.to_string() };
        let rows = aggregate(&text, now, &mut proj);
        assert_eq!(rows.len(), 2);
        let b = &rows[0];
        assert_eq!((b.project.as_str(), b.secs, b.turns, b.tokens), ("/r/b", 3600, 1, 0));
        let a = &rows[1];
        assert_eq!((a.secs, a.turns, a.prev_secs), (150, 2, 60));
        // s1: 1000 - 300 nesta semana, 300 - 100 na anterior; s2: 50.
        assert_eq!((a.tokens, a.prev_tokens), (750, 200));
    }

    #[test]
    fn projeto_e_a_raiz_do_repo() {
        let root = std::env::temp_dir().join(format!("duck-report-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("repo/src/x")).unwrap();
        let mut c = BTreeMap::new();
        let sub = root.join("repo/src/x").to_string_lossy().to_string();
        assert_eq!(project_of(&sub, &mut c), root.join("repo").to_string_lossy());
        assert_eq!(short(&root.join("repo").to_string_lossy()), "repo");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(fmt_secs(3725), "1h02");
        assert_eq!(fmt_tokens(1_250_000), "1.2M");
    }

    #[test]
    fn uso_na_pasta_da_worktree_desde_a_rodada() {
        let l = [
            r#"{"at":100,"cwd":"/r/app-best-a","secs":50,"session":"x","tokens":900}"#,
            r#"{"at":200,"cwd":"/r/app-best-a/src","secs":30,"session":"x","tokens":1500}"#,
            r#"{"at":210,"cwd":"/r/app-best-a","secs":20,"session":"y","tokens":400}"#,
            r#"{"at":220,"cwd":"/r/app-best-ab","secs":99,"session":"z","tokens":7}"#,
            r#"{"at":230,"cwd":"/r/app","secs":99}"#,
        ].join("\n");
        // Desde 150: x gastou 1500-900, y 400; a pasta vizinha "app-best-ab" nao conta.
        assert_eq!(usage_in(&l, "/r/app-best-a/", 150), (50, 1000, 2));
    }
}
