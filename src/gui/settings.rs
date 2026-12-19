//! Tela de configuracoes (Ctrl+,): gerada de um esquema unico. Cada item
//! mostra o valor atual (lido da config real, com o ~/.duck-local.lua) e
//! muda no lugar: Enter liga/desliga ou passa para a proxima opcao, ←/→
//! andam nas opcoes e nos numeros. Grava em ~/.duck-local.lua, e o hot
//! reload aplica na hora.

use super::*;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Bool,
    /// (literal Lua, rotulo)
    Choice(&'static [(&'static str, &'static str)]),
    Num { min: f32, max: f32, step: f32, unit: &'static str },
    /// Abre outra tela (galeria de temas, fontes...).
    Open(&'static str),
}

pub(super) struct Setting {
    pub sec: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    /// Literal Lua do padrao (o mesmo de config::parse).
    pub default: &'static str,
}

const fn set(sec: &'static str, key: &'static str, label: &'static str, kind: Kind, default: &'static str) -> Setting {
    Setting { sec, key, label, kind, default }
}

const YES_NO: Kind = Kind::Bool;

pub(super) const SCHEMA: &[Setting] = &[
    // Aparencia
    set("Aparência", "theme", "Tema", Kind::Open("theme_gallery"), "\"Catppuccin Mocha\""),
    set("Aparência", "opacity", "Opacidade da janela", Kind::Num { min: 0.5, max: 1.0, step: 0.05, unit: "" }, "1"),
    set("Aparência", "backdrop", "Fundo da janela (Windows 11)", Kind::Choice(&[("\"none\"", "sólido"), ("\"mica\"", "Mica"), ("\"acrylic\"", "Acrylic")]), "\"none\""),
    set("Aparência", "tab_bar", "Barra de abas", Kind::Choice(&[("\"top\"", "em cima"), ("\"bottom\"", "embaixo"), ("\"left\"", "na lateral"), ("\"hidden\"", "escondida")]), "\"top\""),
    set("Aparência", "ui.titlebar", "Barra de título", Kind::Choice(&[("\"custom\"", "do Duck"), ("\"native\"", "do sistema")]), "\"custom\""),
    set("Aparência", "ui.density", "Densidade", Kind::Choice(&[("\"comfortable\"", "confortável"), ("\"compact\"", "compacta")]), "\"comfortable\""),
    set("Aparência", "ui.cards", "Panes como cartões (cantos e sombra)", YES_NO, "true"),
    set("Aparência", "ui.radius", "Raio dos cantos", Kind::Num { min: 0.0, max: 16.0, step: 1.0, unit: " px" }, "8"),
    set("Aparência", "ui.glow", "Brilho no pane ativo", YES_NO, "true"),
    set("Aparência", "ui.pane_header", "Cabeçalho do pane", Kind::Choice(&[("\"multi\"", "com vários panes"), ("\"always\"", "sempre"), ("\"off\"", "nunca")]), "\"multi\""),
    set("Aparência", "ui.animations", "Animações", YES_NO, "true"),
    set("Aparência", "padding", "Margem interna do pane", Kind::Num { min: 0.0, max: 24.0, step: 1.0, unit: " px" }, "6"),
    // Fonte
    set("Fonte", "font.family", "Fonte do terminal", Kind::Open("settings_fonts"), "\"JetBrainsMono Nerd Font Mono\""),
    set("Fonte", "font.size", "Tamanho", Kind::Num { min: 8.0, max: 24.0, step: 0.5, unit: " pt" }, "11"),
    set("Fonte", "font.line_height", "Espaçamento de linha", Kind::Num { min: 0.9, max: 2.0, step: 0.05, unit: "" }, "1.2"),
    set("Fonte", "ui.font_weight", "Peso", Kind::Num { min: 100.0, max: 900.0, step: 100.0, unit: "" }, "400"),
    // Terminal
    set("Terminal", "ui.cursor_blink", "Cursor piscando", YES_NO, "false"),
    set("Terminal", "ui.cursor_smooth", "Cursor suave (anima entre posições)", YES_NO, "true"),
    set("Terminal", "scrollback", "Histórico (linhas por pane)", Kind::Num { min: 1000.0, max: 200000.0, step: 5000.0, unit: "" }, "10000"),
    set("Terminal", "ui.collapse_lines", "Recolher saídas com mais de", Kind::Num { min: 0.0, max: 5000.0, step: 100.0, unit: " linhas" }, "300"),
    set("Terminal", "ui.autocomplete", "Autocompletar em popup", Kind::Choice(&[("\"auto\"", "sim"), ("\"off\"", "não")]), "\"auto\""),
    set("Terminal", "ui.syntax", "Realce do comando digitado", Kind::Choice(&[("\"auto\"", "fora do pwsh"), ("\"always\"", "sempre"), ("\"off\"", "não")]), "\"auto\""),
    set("Terminal", "ui.link_preview", "Prévia ao clicar em arquivo", YES_NO, "true"),
    set("Terminal", "shell_integration", "Shell integration (blocos de comando)", YES_NO, "true"),
    set("Terminal", "ime", "Método de entrada (japonês, chinês, coreano)", YES_NO, "true"),
    set("Terminal", "max_fps", "Quadros por segundo", Kind::Choice(&[("0", "sem limite"), ("60", "60"), ("30", "30 (bateria)")]), "0"),
    // Agentes
    set("Agentes", "timeline", "Linha do tempo (foto da pasta a cada passo do agente)", YES_NO, "true"),
    set("Agentes", "confirm_agent_actions", "Confirmar ações dos agentes na janela", YES_NO, "true"),
    set("Agentes", "api_scope", "O que um pane pode fazer pela API", Kind::Choice(&[("\"all\"", "tudo"), ("\"children\"", "só nos panes que criou"), ("\"read\"", "só ler")]), "\"all\""),
    set("Agentes", "notify", "Avisos do sistema", YES_NO, "true"),
    set("Agentes", "notify_command_secs", "Avisar comando longo depois de", Kind::Num { min: 5.0, max: 600.0, step: 5.0, unit: " s" }, "30"),
    // Seguranca
    set("Segurança", "paste_confirm", "Confirmar colar perigoso ou várias linhas", YES_NO, "true"),
    set("Segurança", "clipboard_write", "Programa escrevendo no clipboard (OSC 52)", Kind::Choice(&[("\"ask\"", "perguntar"), ("\"allow\"", "permitir"), ("\"deny\"", "negar")]), "\"ask\""),
    set("Segurança", "secret_mask", "Mascarar segredos na tela", YES_NO, "true"),
    set("Segurança", "audit", "Registro de auditoria", YES_NO, "true"),
    // Atualizacao
    set("Atualização", "update_check", "Procurar versão nova", YES_NO, "true"),
    set("Atualização", "update_auto", "Instalar sozinho (assinada)", YES_NO, "true"),
];

/// Rotulo do valor para a tela.
pub(super) fn value_label(s: &Setting, v: &str) -> String {
    match s.kind {
        Kind::Bool => if v == "true" { "ligado".into() } else { "desligado".into() },
        Kind::Choice(opts) => opts.iter().find(|o| o.0 == v).map(|o| o.1.to_string()).unwrap_or_else(|| v.trim_matches('"').to_string()),
        Kind::Num { unit, .. } => format!("{}{unit}", v),
        Kind::Open(_) => v.trim_matches('"').to_string(),
    }
}

/// Proximo valor (dir = +1/-1). None: o item abre outra tela.
pub(super) fn step(s: &Setting, cur: &str, dir: i32) -> Option<String> {
    match s.kind {
        Kind::Bool => Some(if cur == "true" { "false" } else { "true" }.into()),
        Kind::Choice(opts) => {
            let i = opts.iter().position(|o| o.0 == cur).unwrap_or(0) as i32;
            let n = opts.len() as i32;
            Some(opts[((i + dir) % n + n) as usize % opts.len()].0.to_string())
        }
        Kind::Num { min, max, step, .. } => {
            let v: f32 = cur.parse().unwrap_or(min);
            let nv = ((v + step * dir as f32) / step).round() * step;
            let nv = nv.clamp(min, max);
            Some(if step.fract() == 0.0 { format!("{nv:.0}") } else { format!("{}", (nv * 100.0).round() / 100.0) })
        }
        Kind::Open(_) => None,
    }
}

pub(super) fn find(key: &str) -> Option<&'static Setting> { SCHEMA.iter().find(|s| s.key == key) }

impl Gui {
    /// Valores atuais de todas as chaves do esquema.
    fn settings_values(&self) -> HashMap<&'static str, String> {
        let (_lua, t, _) = config::load();
        SCHEMA.iter().map(|s| (s.key, config::current_value(&t, s.key).unwrap_or_else(|| s.default.to_string()))).collect()
    }

    /// A tela. Reabrindo depois de mudar algo, fica no mesmo item e com a
    /// mesma busca.
    pub(super) fn open_settings(&mut self) {
        let vals = self.settings_values();
        let mut items: Vec<Item> = SCHEMA.iter().map(|s| {
            let v = &vals[s.key];
            let kind = match s.kind { Kind::Bool => "bool", Kind::Choice(_) => "choice", Kind::Num { .. } => "num", Kind::Open(_) => "open" };
            // hint: secao · tipo · valor (o desenho separa; a busca acha por qualquer um)
            Item::new(s.label, format!("{} · {kind} · {}", s.sec, value_label(s, v)), "settings_step", vec![json!(s.key), json!(1)])
        }).collect();
        let more = |label: &str, action: &str, args: Vec<Value>| Item::new(label, "Mais · open · ", action, args);
        items.push(more("Tema a partir do papel de parede", "wallpaper_theme", vec![]));
        items.push(more("Efeito de tela (shader)…", "settings_shaders", vec![]));
        items.push(more("Imagem de fundo…", "setting_prompt", vec![json!("background.image"), json!(""), json!("text")]));
        items.push(more(if self.cfg.translate.enabled { "Tradutor: desligar" } else { "Tradutor: ligar" }, "translate_toggle", vec![]));
        let path = config::config_path().display().to_string();
        let edit = if cfg!(windows) { json!(["pwsh", "-NoProfile", "-Command", format!("notepad '{path}'")]) }
                   else { json!(["sh", "-c", "exec ${VISUAL:-${EDITOR:-vi}} \"$0\"", path]) };
        items.push(more("Abrir ~/.duck.lua no editor (todas as opções)", "spawn", vec![json!({"where": "tab", "cmd": edit})]));
        let mut o = Overlay::list("Configurações · Enter muda · ←/→ ajusta · grava em ~/.duck-local.lua", items);
        o.settings = true;
        if let Some(old) = self.overlay.as_ref().filter(|x| x.settings) {
            o.input = old.input.clone();
            o.filter();
            o.sel = old.sel.min(o.shown.len().saturating_sub(1));
        }
        self.overlay = Some(o);
    }

    /// Muda um item (Enter = +1, ←/→ = -1/+1) e reabre a tela no lugar.
    pub(super) fn settings_step(&mut self, key: &str, dir: i32) {
        let Some(s) = find(key) else { return };
        if let Kind::Open(action) = s.kind {
            if dir > 0 { self.builtin(action, &[]); }
            return;
        }
        let cur = self.settings_values().remove(key).unwrap_or_else(|| s.default.to_string());
        let Some(next) = step(s, &cur, dir) else { return };
        if let Err(e) = config::set_local_setting(key, &next) { return self.flash(&e); }
        self.reload_config_now();
        self.open_settings();
    }

    /// Aplica a config na hora (sem esperar o vigia do arquivo).
    fn reload_config_now(&mut self) {
        self.load_config();
        self.cmd(json!({"cmd": "reload"}));
        self.send_size();
        self.redraw();
    }

    /// Lista das fontes monoespacadas (Enter escolhe).
    pub(super) fn settings_fonts(&mut self) {
        let Some(r) = &self.r else { return };
        let items = r.mono_families().into_iter().map(|f| Item::new(f.clone(), "", "setting", vec![json!("font.family"), json!(format!("{f:?}"))])).collect();
        self.overlay = Some(Overlay::list("Fonte do terminal", items));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passos_de_cada_tipo() {
        let b = find("ui.glow").unwrap();
        assert_eq!(step(b, "true", 1).as_deref(), Some("false"));
        assert_eq!(value_label(b, "false"), "desligado");
        let c = find("tab_bar").unwrap();
        assert_eq!(step(c, "\"top\"", 1).as_deref(), Some("\"bottom\""));
        assert_eq!(step(c, "\"top\"", -1).as_deref(), Some("\"hidden\""), "volta pelo fim");
        assert_eq!(step(c, "\"xyz\"", 1).as_deref(), Some("\"bottom\""), "valor desconhecido comeca do primeiro");
        let n = find("font.line_height").unwrap();
        assert_eq!(step(n, "1.2", 1).as_deref(), Some("1.25"));
        assert_eq!(step(n, "2.0", 1).as_deref(), Some("2"), "no maximo fica");
        let f = find("font.size").unwrap();
        assert_eq!(step(f, "11", -1).as_deref(), Some("10.5"));
        assert_eq!(value_label(f, "11"), "11 pt");
        assert!(step(find("theme").unwrap(), "\"Nord\"", 1).is_none());
    }

    #[test]
    fn esquema_bate_com_a_config() {
        // Toda chave do esquema e valida para o set_local_setting e o padrao
        // do esquema e o mesmo que a config aplica sem nada definido.
        let lua = mlua::Lua::new();
        let empty = lua.create_table().unwrap();
        let cfg = config::parse(&empty);
        let get = |k: &str| -> String {
            match k {
                "opacity" => format!("{}", cfg.opacity), "backdrop" => format!("{:?}", cfg.backdrop), "tab_bar" => format!("{:?}", cfg.tab_bar),
                "padding" => format!("{}", cfg.padding), "font.size" => format!("{}", cfg.font_size), "font.line_height" => format!("{}", cfg.line_height),
                "scrollback" => format!("{}", cfg.scrollback), "max_fps" => format!("{}", cfg.max_fps), "notify" => format!("{}", cfg.notify),
                "paste_confirm" => format!("{}", cfg.paste_confirm), "clipboard_write" => format!("{:?}", cfg.clipboard_write),
                "api_scope" => format!("{:?}", cfg.api_scope), "secret_mask" => format!("{}", cfg.secret_mask), "audit" => format!("{}", cfg.audit),
                "update_check" => format!("{}", cfg.update_check), "update_auto" => format!("{}", cfg.update_auto),
                "shell_integration" => format!("{}", cfg.shell_integration), "ime" => format!("{}", cfg.ime),
                "confirm_agent_actions" => format!("{}", cfg.confirm_agent_actions), "timeline" => format!("{}", cfg.timeline), "notify_command_secs" => format!("{}", cfg.notify_command_secs),
                "ui.cards" => format!("{}", cfg.ui.cards), "ui.glow" => format!("{}", cfg.ui.glow), "ui.animations" => format!("{}", cfg.ui.animations),
                "ui.radius" => format!("{}", cfg.ui.radius), "ui.titlebar" => format!("{:?}", cfg.ui.titlebar), "ui.density" => format!("{:?}", cfg.ui.density),
                "ui.pane_header" => format!("{:?}", cfg.pane_header), "ui.font_weight" => format!("{}", cfg.ui.font_weight),
                "ui.cursor_blink" => format!("{}", cfg.ui.cursor_blink), "ui.cursor_smooth" => format!("{}", cfg.ui.cursor_smooth),
                "ui.collapse_lines" => format!("{}", cfg.ui.collapse_lines), "ui.autocomplete" => format!("{:?}", cfg.ui.autocomplete),
                "ui.syntax" => format!("{:?}", cfg.ui.syntax), "ui.link_preview" => format!("{}", cfg.ui.link_preview),
                _ => String::new(),
            }
        };
        for s in SCHEMA {
            let want = get(s.key);
            if want.is_empty() { continue; }
            assert_eq!(want, s.default, "padrao de {}", s.key);
            if let Kind::Choice(opts) = s.kind { assert!(opts.iter().any(|o| o.0 == s.default), "padrao fora das opcoes: {}", s.key); }
        }
    }
}
