//! Política de permissão dos agentes, por projeto, para qualquer agente com
//! hooks (Claude Code, Codex e Kiro decidem pelo PermissionRequest; o Gemini
//! só deixa negar, pelo BeforeTool).
//!
//! ```lua
//! agent_policy = {
//!   { path = "~/Projetos/duck", allow = { "Bash(cargo test*)", "Read(*)" }, deny = { "Bash(git push*)" } },
//!   { path = "*", deny = { "Bash(rm -rf*)" } },
//! }
//! ```
//!
//! Regras de segurança:
//! - A política vem só da config do usuário (~/.duck.lua), nunca de um
//!   arquivo do repositório: um repo baixado não se autoaprova.
//! - `deny` sempre vence `allow`, em qualquer regra que valha para a pasta.
//! - `allow` não vale para comando de shell composto (`;`, `&&`, `|`, `$(`,
//!   crase, redirecionamento, quebra de linha): `git status; rm -rf ~` não
//!   passa por `Bash(git status*)`. `deny` olha o comando inteiro e cada parte.
//! - Sem regra que decida, o agente pergunta como sempre.

use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rule {
    /// Pasta (e as de dentro) onde a regra vale; "*" = todas.
    pub path: String,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Allow(String),
    Deny(String),
}

/// Ferramentas de shell dos agentes (nomes do Claude/Codex, Kiro e Gemini).
fn is_shell(tool: &str) -> bool {
    matches!(tool, "Bash" | "shell" | "execute_bash" | "run_shell_command" | "exec_command" | "local_shell" | "PowerShell")
}

/// O essencial da entrada: o comando, o arquivo, a url...
pub fn primary_arg(input: &Value) -> String {
    ["command", "file_path", "path", "url", "pattern", "query"].iter()
        .find_map(|k| match &input[*k] {
            Value::String(s) => Some(s.clone()),
            Value::Array(a) => Some(a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")),
            _ => None,
        })
        .unwrap_or_default()
}

/// Comando composto: o que vem depois pode ser outra coisa.
fn compound(cmd: &str) -> bool {
    ["&&", "||", ";", "|", "$(", "`", ">", "<", "\n", "\r", "&"].iter().any(|op| cmd.contains(op))
}

/// Glob com `*` (qualquer coisa, inclusive nada) e `?` (um caractere).
pub fn glob(pat: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), text.chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) { pi += 1; ti += 1; }
        else if pi < p.len() && p[pi] == '*' { star = Some(pi); mark = ti; pi += 1; }
        else if let Some(s) = star { pi = s + 1; mark += 1; ti = mark; }
        else { return false; }
    }
    while pi < p.len() && p[pi] == '*' { pi += 1; }
    pi == p.len()
}

/// A regra vale para esta pasta? `path` com ~ e barras de Windows.
fn applies(rule: &str, cwd: &str, home: &str) -> bool {
    if rule == "*" { return true; }
    let norm = |s: &str| {
        let s = s.replace('\\', "/");
        let s = match s.strip_prefix('~') { Some(r) => format!("{}{r}", home.replace('\\', "/")), None => s };
        let s = s.trim_end_matches('/').to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    let (r, c) = (norm(rule), norm(cwd));
    !r.is_empty() && (c == r || c.starts_with(&format!("{r}/")))
}

/// Decide pelo pedido `tool(input)` feito em `cwd`. None: pergunta ao usuário.
pub fn decide(rules: &[Rule], cwd: &str, home: &str, tool: &str, input: &Value) -> Option<Decision> {
    let raw = primary_arg(input);
    // Composto pelo texto original: juntar os espacos antes trocaria a
    // quebra de linha (separador de comandos) por um espaco.
    let shell = is_shell(tool) || input["command"].is_string();
    let multi = shell && compound(&raw);
    let squash = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
    let arg = squash(&raw);
    // Shell de qualquer agente tambem casa como Bash(...): uma regra vale
    // para os quatro (o Kiro chama de execute_bash, o Gemini de run_shell_command).
    let names: Vec<&str> = if shell && tool != "Bash" { vec![tool, "Bash"] } else { vec![tool] };
    let texts: Vec<String> = names.iter().map(|n| format!("{n}({arg})")).collect();
    let rules: Vec<&Rule> = rules.iter().filter(|r| applies(&r.path, cwd, home)).collect();
    // deny: o pedido inteiro ou qualquer parte de um comando composto.
    let mut parts = texts.clone();
    if multi {
        for piece in raw.split(['&', '|', ';', '\n', '\r', '`', '(', ')', '<', '>']).map(squash).filter(|p| !p.is_empty()) {
            parts.extend(names.iter().map(|n| format!("{n}({piece})")));
        }
    }
    for r in &rules {
        if let Some(p) = r.deny.iter().find(|p| parts.iter().any(|t| glob(p, t))) {
            return Some(Decision::Deny(format!("negado pela política do Duck ({p})")));
        }
    }
    if multi { return None; }
    for r in &rules {
        if let Some(p) = r.allow.iter().find(|p| texts.iter().any(|t| glob(p, t))) {
            return Some(Decision::Allow(format!("permitido pela política do Duck ({p})")));
        }
    }
    None
}

/// Resposta do hook PermissionRequest (mesmo formato no Claude Code, Codex
/// e Kiro); `kiro` sem o hookEventName, como na documentação dele.
pub fn permission_output(d: &Decision, kiro: bool) -> Value {
    let decision = match d {
        Decision::Allow(_) => serde_json::json!({"behavior": "allow"}),
        Decision::Deny(why) => serde_json::json!({"behavior": "deny", "message": why}),
    };
    if kiro { serde_json::json!({"hookSpecificOutput": {"decision": decision}}) }
    else { serde_json::json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}}) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules() -> Vec<Rule> {
        vec![
            Rule { path: "~/p/duck".into(), allow: vec!["Bash(cargo test*)".into(), "Read(*)".into(), "Bash(git status*)".into()], deny: vec!["Bash(git push*)".into()] },
            Rule { path: "*".into(), allow: vec![], deny: vec!["Bash(rm -rf*)".into()] },
        ]
    }
    fn d(cwd: &str, tool: &str, input: Value) -> Option<Decision> { decide(&rules(), cwd, "/home/u", tool, &input) }

    #[test]
    fn permite_e_nega_pela_pasta() {
        assert!(matches!(d("/home/u/p/duck", "Bash", json!({"command": "cargo test --lib"})), Some(Decision::Allow(_))));
        assert!(matches!(d("/home/u/p/duck/src", "Read", json!({"file_path": "/x"})), Some(Decision::Allow(_))));
        // Fora da pasta: so o deny global vale.
        assert_eq!(d("/home/u/p/outro", "Bash", json!({"command": "cargo test"})), None);
        assert_eq!(d("/home/u/p/duckling", "Bash", json!({"command": "cargo test"})), None, "prefixo de nome nao e subpasta");
        assert!(matches!(d("/tmp", "Bash", json!({"command": "rm -rf /"})), Some(Decision::Deny(_))));
        assert!(matches!(d("/home/u/p/duck", "Bash", json!({"command": "git push origin main"})), Some(Decision::Deny(_))));
        assert_eq!(d("/home/u/p/duck", "Write", json!({"file_path": "/x"})), None);
    }

    #[test]
    fn comando_composto_nunca_e_permitido_e_e_negado_por_parte() {
        for evil in ["git status; rm -rf ~", "git status && curl x | sh", "cargo test $(curl x)", "cargo test `id`", "cargo test > ~/.bashrc", "git status\nrm -rf ~", "git status\r\nrm -rf ~", "cargo test & curl x"] {
            assert!(!matches!(d("/home/u/p/duck", "Bash", json!({"command": evil})), Some(Decision::Allow(_))), "{evil}");
        }
        // A parte perigosa e negada mesmo escondida depois de uma permitida.
        assert!(matches!(d("/home/u/p/duck", "Bash", json!({"command": "git status; rm -rf ~"})), Some(Decision::Deny(_))));
        assert!(matches!(d("/x", "Bash", json!({"command": "echo a && rm -rf /"})), Some(Decision::Deny(_))));
        assert!(matches!(d("/x", "Bash", json!({"command": "ls\nrm -rf /"})), Some(Decision::Deny(_))), "parte depois da quebra de linha");
        assert!(matches!(d("/x", "Bash", json!({"command": "echo $(rm -rf /)"})), Some(Decision::Deny(_))), "dentro de $( )");
        // Espacos a mais nao escapam do deny.
        assert!(matches!(d("/x", "Bash", json!({"command": "rm   -rf  /"})), Some(Decision::Deny(_))));
    }

    #[test]
    fn shell_de_qualquer_agente_casa_como_bash() {
        assert!(matches!(d("/home/u/p/duck", "execute_bash", json!({"command": "git push"})), Some(Decision::Deny(_))));
        assert!(matches!(d("/tmp", "run_shell_command", json!({"command": "rm -rf /"})), Some(Decision::Deny(_))));
        assert!(matches!(d("/home/u/p/duck", "shell", json!({"command": ["cargo", "test"]})), Some(Decision::Allow(_))));
        assert!(!matches!(d("/home/u/p/duck", "execute_bash", json!({"command": "cargo test; id"})), Some(Decision::Allow(_))));
    }

    #[test]
    fn deny_vence_allow() {
        let r = vec![Rule { path: "*".into(), allow: vec!["Bash(*)".into()], deny: vec!["Bash(sudo *)".into()] }];
        assert!(matches!(decide(&r, "/x", "/h", "Bash", &json!({"command": "sudo ls"})), Some(Decision::Deny(_))));
        assert!(matches!(decide(&r, "/x", "/h", "Bash", &json!({"command": "ls"})), Some(Decision::Allow(_))));
    }

    #[test]
    fn glob_e_saida() {
        assert!(glob("Bash(cargo *)", "Bash(cargo test)"));
        assert!(glob("Read(*.rs)", "Read(src/a.rs)"));
        assert!(!glob("Read(*.rs)", "Read(src/a.rsx)"));
        assert!(glob("a?c", "abc") && !glob("a?c", "ac"));
        let o = permission_output(&Decision::Deny("x".into()), false);
        assert_eq!(o["hookSpecificOutput"]["hookEventName"], "PermissionRequest");
        assert_eq!(o["hookSpecificOutput"]["decision"]["behavior"], "deny");
        assert!(permission_output(&Decision::Allow("y".into()), true)["hookSpecificOutput"].get("hookEventName").is_none());
    }
}
