//! Tela da linha do tempo (Ctrl+Shift+Y): os passos do agente neste
//! repositorio (crate::timeline), com diff, voltar e desfazer.

use super::*;
use crate::timeline::{split_labels, Repo};

impl Gui {
    /// Repositorio e sessao do pane ativo (a do agente, senao a mais recente).
    fn timeline_target(&self) -> Option<(Repo, String)> {
        let p = self.active()?;
        let repo = Repo::at(&p.cwd)?;
        let session = p.session.as_deref().map(crate::timeline::clean_session)
            .filter(|s| repo.sessions().iter().any(|x| &x.0 == s))
            .or_else(|| repo.sessions().into_iter().next().map(|s| s.0))?;
        Some((repo, session))
    }

    pub(super) fn open_agent_timeline(&mut self) {
        let Some((repo, session)) = self.timeline_target() else {
            // Sem fotos aqui: o transcript (so Claude) ainda ajuda.
            return self.open_timeline();
        };
        let steps = repo.steps(&session);
        let top = repo.top.to_string_lossy().to_string();
        let mut items = Vec::new();
        for (i, s) in steps.iter().enumerate().rev() {
            let (asks, tools) = split_labels(&s.labels());
            let stat = if i == 0 { "ponto de partida".to_string() } else { repo.diffstat(&steps[i - 1].commit, &s.commit) };
            let ask = asks.last().map(|a| format!(" · {}", a.chars().take(60).collect::<String>())).unwrap_or_default();
            items.push(Item::new(format!("{i:>3}  {}", if i == 0 { "início".to_string() } else { tools }),
                format!("{stat} · há {}{ask}", ago(s.at)), "timeline_step",
                vec![json!(top), json!(session), json!(i)]));
        }
        items.push(Item::new("Transcript do Claude (detalhado)", "o que ele leu, editou e pensou", "agent_timeline_transcript", vec![]));
        let off = repo.off_reason().map(|r| format!(" · DESLIGADA: {}", r.trim())).unwrap_or_default();
        self.overlay = Some(Overlay::list(&format!("Linha do tempo · {} · {} passos · Enter: diff, voltar, desfazer{off}",
            crate::report::short(&top), steps.len().saturating_sub(1)), items));
    }

    /// Menu de um passo.
    pub(super) fn timeline_step(&mut self, top: &str, session: &str, i: usize) {
        let Some(repo) = Repo::at(top) else { return };
        let steps = repo.steps(session);
        let Some(s) = steps.get(i) else { return };
        let (asks, tools) = split_labels(&s.labels());
        let a = |label: &str, hint: &str, action: &str| Item::new(label, hint, action, vec![json!(top), json!(session), json!(i)]);
        let mut items = Vec::new();
        if i > 0 {
            let files = repo.files(&steps[i - 1].commit, &s.commit);
            items.push(a("Ver o diff deste passo", &format!("{} arquivo(s)", files.len()), "timeline_diff"));
            items.push(a("Desfazer só este passo", "mantém o que veio depois", "timeline_undo_ask"));
        }
        if i + 1 < steps.len() {
            items.push(a(&format!("Voltar a pasta para depois do passo {i}"), "desfaz os passos seguintes (dá para refazer)", "timeline_rewind_ask"));
        }
        items.push(a("Bifurcar daqui", "worktree nova com a pasta deste passo e um agente novo", "timeline_fork_ask"));
        items.push(a("Ver tudo desde este passo até agora", "diff acumulado", "timeline_diff_since"));
        let title = format!("Passo {i}: {}{}", tools.chars().take(80).collect::<String>(),
            asks.last().map(|x| format!(" ({})", x.chars().take(60).collect::<String>())).unwrap_or_default());
        self.overlay = Some(Overlay::list(&title, items));
    }

    /// Worktree nova saindo do HEAD daquele passo, com os arquivos da foto,
    /// e um agente novo nela (o mesmo perfil do "agente numa worktree").
    pub(super) fn timeline_fork(&mut self, top: &str, session: &str, i: usize, branch: &str) {
        let branch = branch.trim().replace(' ', "-");
        if branch.is_empty() { return; }
        let Some(repo) = Repo::at(top) else { return };
        let steps = repo.steps(session);
        let Some(s) = steps.get(i) else { return };
        let start = s.meta["head"].as_str().map(String::from);
        let (dest, line, port, _, _) = match self.make_worktree_at(top, 0, &branch, start.as_deref()) { Ok(x) => x, Err(e) => return self.flash(&e) };
        let Some(fork) = Repo::at(&dest) else { return self.flash("worktree criada, mas sem git nela") };
        if let Err(e) = fork.checkout_snapshot(&s.commit) { return self.flash(&format!("worktree {dest} criada, mas a foto não entrou: {e}")); }
        self.cmd(json!({"cmd": "spawn", "where": "tab", "cwd": dest, "title": format!("⎇ {branch}"), "type": line}));
        self.flash(&format!("Bifurcado do passo {i}: {dest} (branch {branch}, porta {port}); agente subindo"));
    }

    pub(super) fn timeline_action(&mut self, action: &str, top: &str, session: &str, i: usize) {
        let Some(repo) = Repo::at(top) else { return };
        let steps = repo.steps(session);
        let Some(s) = steps.get(i) else { return };
        let diff = |from: &str, to: &str| crate::shell_keep(&format!("git -C '{top}' -c color.ui=always --no-pager diff --stat {from} {to}; git -C '{top}' -c color.ui=always --no-pager diff {from} {to}"));
        let back = |label: &str, act: &str| Item::new(label, "", act, vec![json!(top), json!(session), json!(i)]);
        match action {
            "timeline_diff" if i > 0 => self.builtin("popup", &[diff(&steps[i - 1].commit, &s.commit)]),
            "timeline_diff_since" => {
                let last = &steps[steps.len() - 1].commit;
                self.builtin("popup", &[diff(&s.commit, last)]);
            }
            "timeline_rewind_ask" => self.overlay = Some(Overlay::dialog(
                &format!("Voltar a pasta para depois do passo {i}? Os {} passo(s) seguintes saem dos arquivos (o Duck tira uma foto antes: dá para refazer pela linha do tempo).", steps.len() - 1 - i),
                vec![Item::new("Cancelar", "Esc", "", vec![]), back("Voltar", "timeline_rewind")])),
            "timeline_undo_ask" => self.overlay = Some(Overlay::dialog(
                &format!("Desfazer só o passo {i}? O que veio depois fica (se mexeu nos mesmos trechos, não encaixa e nada muda)."),
                vec![Item::new("Cancelar", "Esc", "", vec![]), back("Desfazer", "timeline_undo")])),
            "timeline_fork_ask" => {
                let short: String = session.chars().take(6).collect();
                self.overlay = Some(Overlay::prompt(&format!("Bifurcar do passo {i}: nome da branch nova"), &format!("fork/{short}-p{i}"), "timeline_fork", vec![json!(top), json!(session), json!(i)]));
            }
            "timeline_rewind" => match repo.restore(session, &s.commit, &format!("voltar ao passo {i}")) {
                Ok((m, d)) => self.flash(&format!("Pasta como depois do passo {i}: {m} arquivo(s) voltaram, {d} apagado(s). Ctrl+Shift+Y refaz.")),
                Err(e) => self.flash(&format!("Não deu para voltar: {e}")),
            },
            "timeline_undo" if i > 0 => match repo.undo(session, &steps[i - 1].commit, &s.commit, &format!("desfazer o passo {i}")) {
                Ok(()) => self.flash(&format!("Passo {i} desfeito. Ctrl+Shift+Y refaz.")),
                Err(e) => self.flash(&format!("Não deu para desfazer: {e}")),
            },
            _ => {}
        }
    }
}

fn ago(t: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let d = now.saturating_sub(t);
    match d { 0..=59 => format!("{d}s"), 60..=3599 => format!("{}min", d / 60), 3600..=86399 => format!("{}h", d / 3600), _ => format!("{}d", d / 86400) }
}
