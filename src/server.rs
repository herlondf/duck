//! `duck server`: o mux. Os shells nao moram aqui: cada pane tem um
//! `duck ptyhost` (src/ptyhost.rs) dono do ConPTY. Se este processo cair,
//! os shells continuam; o proximo server reconecta e refaz abas e splits a
//! partir de live.json.
//!
//! Estado em `Mux` atras de um Mutex; o terminal de cada pane (`Vt`) tem lock
//! proprio (ordem: Mux -> Vt -> filas; detalhes em `Vt`). Threads:
//!   - accept: uma por conexao (request/response em JSON por linha);
//!   - por pane: leitora (host -> parser VT) e escritora (fila -> host);
//!   - eventos do terminal (titulo, bell, clipboard, respostas a queries);
//!   - agentes (a cada 2s), autosave/checkpoint, live.json, flush do
//!     synchronized output, acoes atrasadas (`later`).
//! Clientes com `subscribe` recebem frames: a 1a vez a tela inteira, depois
//! so as linhas que mudaram (e quanto a tela rolou, `shift`). As linhas ficam
//! montadas por pane (`RowCache`), entao 3 janelas custam quase o mesmo que 1.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::event::{Event as TE, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{self, Color as AC, CursorShape, NamedColor, Rgb as ARgb};
use interprocess::local_socket::{prelude::*, GenericNamespaced, ListenerOptions, Stream};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{self, Config};
use crate::proto;
use crate::ptyhost;

mod cmds;
mod mobile;

pub type Id = u64;

fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

// ------------------------------------------------------------------ layout

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect { pub x: u16, pub y: u16, pub w: u16, pub h: u16 }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Node {
    Leaf(Id),
    /// vertical = lado a lado (split a direita); senao um em cima do outro.
    Split { vertical: bool, ratio: f32, a: Box<Node>, b: Box<Node> },
}

impl Node {
    pub fn layout(&self, r: Rect, out: &mut Vec<(Id, Rect)>) {
        match self {
            Node::Leaf(id) => out.push((*id, r)),
            Node::Split { vertical, ratio, a, b } => {
                let (ra, rb) = split_rect(r, *vertical, *ratio);
                a.layout(ra, out);
                b.layout(rb, out);
            }
        }
    }
    pub fn leaves(&self) -> Vec<Id> {
        fn walk(n: &Node, v: &mut Vec<Id>) {
            match n { Node::Leaf(id) => v.push(*id), Node::Split { a, b, .. } => { walk(a, v); walk(b, v); } }
        }
        let mut v = Vec::new();
        walk(self, &mut v);
        v
    }
    pub fn contains(&self, id: Id) -> bool { self.leaves().contains(&id) }
    pub fn replace(&mut self, old: Id, new: Id) -> bool {
        match self {
            Node::Leaf(id) if *id == old => { *id = new; true }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.replace(old, new) || b.replace(old, new),
        }
    }
    pub fn split_leaf(&mut self, target: Id, new: Id, vertical: bool) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split { vertical, ratio: 0.5, a: Box::new(Node::Leaf(target)), b: Box::new(Node::Leaf(new)) };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split_leaf(target, new, vertical) || b.split_leaf(target, new, vertical),
        }
    }
    /// Remove a folha; o irmao sobe no lugar do split. None = arvore vazia.
    pub fn remove(self, target: Id) -> Option<Node> {
        match self {
            Node::Leaf(id) if id == target => None,
            Node::Leaf(_) => Some(self),
            Node::Split { vertical, ratio, a, b } => match (a.remove(target), b.remove(target)) {
                (Some(a), Some(b)) => Some(Node::Split { vertical, ratio, a: Box::new(a), b: Box::new(b) }),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            },
        }
    }
    /// Move o divisor mais proximo (da orientacao pedida) que contem o pane.
    pub fn adjust(&mut self, r: Rect, target: Id, vertical: bool, delta: i32) -> bool {
        let Node::Split { vertical: v, ratio, a, b } = self else { return false };
        if !a.contains(target) && !b.contains(target) { return false; }
        let (ra, rb) = split_rect(r, *v, *ratio);
        if a.adjust(ra, target, vertical, delta) || b.adjust(rb, target, vertical, delta) { return true; }
        if *v != vertical { return false; }
        let size = if *v { r.w } else { r.h } as f32;
        if size < 3.0 { return false; }
        *ratio = ((*ratio * size + delta as f32) / size).clamp(0.05, 0.95);
        true
    }
}

pub fn split_rect(r: Rect, vertical: bool, ratio: f32) -> (Rect, Rect) {
    if vertical {
        let wa = (((r.w.saturating_sub(1)) as f32 * ratio).round() as u16).clamp(1, r.w.saturating_sub(2).max(1));
        (Rect { w: wa, ..r }, Rect { x: r.x + wa + 1, w: r.w.saturating_sub(wa + 1).max(1), ..r })
    } else {
        let ha = (((r.h.saturating_sub(1)) as f32 * ratio).round() as u16).clamp(1, r.h.saturating_sub(2).max(1));
        (Rect { h: ha, ..r }, Rect { y: r.y + ha + 1, h: r.h.saturating_sub(ha + 1).max(1), ..r })
    }
}

// ------------------------------------------------------------------ estado

#[derive(Clone)]
struct Listener { pane: Id, tx: Sender<(Id, TE)> }
impl EventListener for Listener {
    fn send_event(&self, e: TE) { let _ = self.tx.send((self.pane, e)); }
}

struct Dims { cols: usize, lines: usize }
impl Dimensions for Dims {
    fn total_lines(&self) -> usize { self.lines }
    fn screen_lines(&self) -> usize { self.lines }
    fn columns(&self) -> usize { self.cols }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    pub state: String,
    pub since: u64,
    /// "hook" (o agente avisou), "osc" (OSC 7501 do programa) ou "auto"
    /// (heuristica). Hook e OSC mandam.
    pub source: String,
    pub session: Option<String>,
    pub config_dir: Option<String>,
    /// Tokens de contexto da ultima resposta (o hook le do transcript).
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// Tokens gastos na sessao inteira (orcamento).
    #[serde(default)]
    pub session_tokens: Option<u64>,
    /// Progresso do plano do agente (TaskCreate/TaskUpdate ou TodoWrite).
    #[serde(default)]
    pub todo_done: Option<u32>,
    #[serde(default)]
    pub todo_total: Option<u32>,
    /// Ultimo pedido feito ao agente (hook UserPromptSubmit) e o passo do
    /// plano em andamento: aparecem na previa da aba.
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub step: Option<String>,
    /// Texto do estado: o pedido de aprovacao (Bash(npm test)) ou o `msg=` do OSC 7501.
    #[serde(default)]
    pub msg: Option<String>,
    /// Ultimo evento do hook (PreToolUse, Stop...) ou "osc", e quando (epoch).
    #[serde(default)]
    pub event: Option<String>,
    #[serde(default)]
    pub event_at: Option<u64>,
    /// Quando passou a done: o `wait --state done` vale mesmo se ja virou idle (visto).
    #[serde(default)]
    pub done_at: Option<u64>,
    #[serde(skip)]
    pub hook_at: Option<Instant>,
    /// Segundos trabalhando no turno em andamento (relatorio: crate::report).
    #[serde(skip)]
    pub work_secs: u64,
    /// O turno acabou e falta gravar (depois que os tokens do hook chegam).
    #[serde(skip)]
    pub turn_end: bool,
}

/// Bloco de comando (shell integration, OSC 133). Linhas em coordenada
/// absoluta: historico + linha da tela no momento da marca.
/// ponytail: com o historico cheio as linhas antigas saem e as marcas velhas
/// deslizam; vale enquanto o scrollback nao enche.
#[derive(Clone, Debug, Default)]
struct Mark {
    prompt: i64,
    /// Onde comeca o que o usuario digita (133;B): linha absoluta e coluna.
    input: Option<(i64, usize)>,
    command: String,
    out_start: Option<i64>,
    out_end: Option<i64>,
    exit: Option<i32>,
    started: Option<Instant>,
    dur_ms: Option<u64>,
}

/// Resize: colunas, linhas e o tamanho da celula em pixels (0 = desconhecido).
enum Io { Data(Vec<u8>), Resize(u16, u16, u16, u16), Kill }

/// Terminal do pane (grade + parser VT) com lock proprio: a saida de um pane
/// e parseada sem segurar o Mux, e o frame de um pane nao espera o parse de
/// outro. Ordem dos locks: Mux -> Vt -> timers. Nunca pegar o Mux segurando
/// um Vt, nem dois Vt ao mesmo tempo (o mutex nao e reentrante: quem segura o
/// guard nao chama funcao que pega o Vt de novo).
struct Vt {
    term: Term<Listener>,
    parser: ansi::Processor,
    /// Sobe a cada acesso mutavel (saida, resize, rolagem): o cache de linhas
    /// do frame e o da tela do agente valem enquanto ele nao muda.
    gen: u64,
    /// Imagens (kitty, sixel, iTerm2): o filtro na frente do parser.
    gfx: crate::gfx::Gfx,
}

impl Vt {
    fn new(term: Term<Listener>, parser: ansi::Processor) -> Vt { Vt { term, parser, gen: 0, gfx: crate::gfx::Gfx::new() } }

    /// Passa a saida pelo parser; devolve quantas linhas o historico perdeu (ESC[3J).
    /// Imagem no meio: o espaco dela vai para a grade (ver crate::gfx).
    fn advance(&mut self, data: &[u8]) -> usize {
        let before = self.term.history_size();
        match self.gfx.split(data) {
            None => self.parser.advance(&mut self.term, data),
            Some(pieces) => for piece in pieces {
                match piece {
                    crate::gfx::Piece::Text(t) => self.parser.advance(&mut self.term, &t),
                    crate::gfx::Piece::Place(mut pl) => {
                        let col = self.term.grid().cursor.point.column.0;
                        self.gfx.fit(&mut pl, self.term.columns().saturating_sub(col) as u16);
                        let seq = self.gfx.place_seq(&pl, col);
                        self.parser.advance(&mut self.term, seq.as_bytes());
                    }
                }
            },
        }
        before.saturating_sub(self.term.history_size())
    }

    /// Respostas do protocolo de imagens (OK/erro do kitty) a mandar ao app.
    fn take_replies(&mut self) -> Vec<u8> { std::mem::take(&mut self.gfx.replies) }
}

/// Guard do Vt: leitura nao mexe no `gen`; qualquer `&mut` sobe ele.
struct VtGuard<'a>(MutexGuard<'a, Vt>);
impl std::ops::Deref for VtGuard<'_> {
    type Target = Vt;
    fn deref(&self) -> &Vt { &self.0 }
}
impl std::ops::DerefMut for VtGuard<'_> {
    fn deref_mut(&mut self) -> &mut Vt { self.0.gen = self.0.gen.wrapping_add(1); &mut self.0 }
}
fn lock_vt(v: &Mutex<Vt>) -> VtGuard<'_> { VtGuard(v.lock().unwrap_or_else(|e| e.into_inner())) }

fn abs_cursor(t: &Term<Listener>) -> i64 { t.history_size() as i64 + t.grid().cursor.point.line.0 as i64 }

struct Pane {
    vt: Arc<Mutex<Vt>>,
    /// Linhas ja montadas (texto + cores) da ultima vez: o frame so remonta o que mudou.
    cache: RowCache,
    /// Dica de pergunta na tela do agente (12 ultimas linhas), pelo `gen` do Vt.
    tail: Option<(u64, Option<&'static str>)>,
    io: Sender<Io>,
    /// pid do ptyhost: raiz da arvore de processos do pane.
    pid: Option<u32>,
    title: String,
    cwd: String,
    domain: String,
    cmd: Vec<String>,
    agent: Option<Agent>,
    attention: bool,
    last_output: Instant,
    cols: u16,
    rows: u16,
    /// Pane que criou este pela API (escopo "children").
    parent: Option<Id>,
    /// Token do pane (DUCK_TOKEN): identifica quem chama a API.
    token: String,
    /// Modo privado: texto fora do autosave e da leitura por outros panes.
    private: bool,
    marks: Vec<Mark>,
    /// Portas locais vistas na saida (localhost:3000): viram link e vao para a barra.
    ports: std::collections::BTreeSet<u16>,
    /// Recados para o agente: entregues quando ele parar (done/idle).
    queue: Vec<String>,
    /// Ultimo recado entregue: o proximo espera o agente pegar este (dois
    /// colados no mesmo prompt viram um so, ou o segundo cai no meio do trabalho).
    delivered_at: Option<Instant>,
    /// Gravacao asciinema (.cast v2) em andamento.
    rec: Option<(std::fs::File, Instant, String)>,
    /// O ConPTY repassa os OSC na hora mas repinta o texto depois: a posicao
    /// das marcas de prompt (A/B) e do fim do comando (D) so vale quando a
    /// saida sossega. Ate la ficam pendentes.
    marks_pending: bool,
    /// Resize: o ConPTY refaz a quebra de linhas e repinta; as marcas antigas
    /// precisam ser reancoradas pelo texto do comando.
    reanchor: bool,
    /// Ao reconectar, o replay da saida antiga re-dispara queries do app;
    /// as respostas nao podem ir para o shell como se fossem digitadas.
    mute_replies_until: Instant,
    bell_at: Option<Instant>,
    /// OSC 9;4: (estado 1=normal 2=erro 3=indeterminado 4=pausa, %).
    progress: Option<(u8, u8)>,
    /// Segredos ja avisados (hash) e os novos ainda por avisar (inicio do token).
    secrets_seen: std::collections::HashSet<u64>,
    secrets_new: Vec<String>,
    /// "Mostrar segredos": a mascara sai ate este instante.
    reveal_until: Option<Instant>,
}

impl Pane {
    /// Depois de um resize: acha cada comando no texto (de baixo para cima) e
    /// recalcula prompt, inicio e fim da saida. Bloco cujo comando nao aparece
    /// mais (saiu do historico) perde a posicao.
    fn reanchor_marks(&mut self, t: &Term<Listener>) {
        let h = t.history_size() as i64;
        let top = t.topmost_line().0;
        let cols = self.cols.max(1) as usize;
        let mut from = t.bottommost_line().0;
        let n = self.marks.len();
        for i in (0..n).rev() {
            let cmd = self.marks[i].command.clone();
            if cmd.is_empty() { continue; } // prompt atual: resolvido pelo cursor
            let needle: String = cmd.chars().take(16).collect();
            let mut found = None;
            let mut l = from;
            while l >= top {
                if line_text(t, l).contains(&needle) { found = Some(l); break; }
                l -= 1;
            }
            let k = &mut self.marks[i];
            match found {
                Some(l) => {
                    let line = line_text(t, l);
                    let col = line.find(&needle).map(|b| line[..b].chars().count()).unwrap_or(0);
                    let abs = h + l as i64;
                    let rows = (col + cmd.chars().count()).div_ceil(cols).max(1) as i64;
                    k.prompt = abs;
                    k.input = Some((abs, col));
                    if k.out_start.is_some() { k.out_start = Some(abs + rows); }
                    from = l - 1;
                }
                None => { k.prompt = i64::MIN / 2; k.input = None; k.out_start = None; k.out_end = None; }
            }
        }
        // Cada bloco termina onde o proximo comeca.
        for i in 0..n.saturating_sub(1) {
            let next = self.marks[i + 1].prompt;
            if self.marks[i].out_end.is_some() && next > i64::MIN / 2 { self.marks[i].out_end = Some(next); }
        }
    }

    /// O historico encolheu (o `clear` manda ESC[3J): cada linha absoluta
    /// subiu `by`. Desloca as marcas; as que sumiram com o historico saem
    /// (senao o cartao, o selo e a barra de um comando velho caem por cima
    /// do texto novo). O comando ainda rodando fica, sem posicao do prompt.
    fn history_shrank(&mut self, by: usize) { shift_marks(&mut self.marks, by as i64); }
    /// Pode receber recado agora: agente parado e o ultimo recado ja assentou.
    fn ready_for_msg(&self) -> bool {
        self.agent.as_ref().is_some_and(|a| a.state == "done" || a.state == "idle")
            && self.delivered_at.is_none_or(|t| t.elapsed() >= MSG_SETTLE)
    }
    /// Passa a saida pelo parser vigiando o historico (ESC[3J o apaga).
    fn advance(&mut self, data: &[u8]) {
        let (lost, replies) = { let mut g = self.vt(); (g.advance(data), g.take_replies()) };
        if lost > 0 { self.history_shrank(lost); }
        if !replies.is_empty() && Instant::now() >= self.mute_replies_until { self.write(&replies); }
    }
    fn vt(&self) -> VtGuard<'_> { lock_vt(&self.vt) }

    fn write(&self, b: &[u8]) { let _ = self.io.send(Io::Data(b.to_vec())); }
    /// Fixa as marcas pendentes na posicao atual do cursor (fim do prompt):
    /// prompt e inicio do texto digitado na linha do cursor; o comando
    /// anterior termina antes dela.
    fn resolve_marks(&mut self) {
        if !self.marks_pending || self.last_output.elapsed() < Duration::from_millis(40) { return; }
        self.marks_pending = false;
        let vt = self.vt.clone();
        let g = lock_vt(&vt);
        if std::mem::take(&mut self.reanchor) { self.reanchor_marks(&g.term); }
        let abs = abs_cursor(&g.term);
        let col = g.term.grid().cursor.point.column.0;
        drop(g);
        let n = self.marks.len();
        if let Some(k) = self.marks.last_mut() {
            if k.out_start.is_none() {
                k.prompt = abs;
                if k.input.is_some() { k.input = Some((abs, col)); }
            }
        }
        if n >= 2 {
            let prev = &mut self.marks[n - 2];
            if prev.out_end.is_some() { prev.out_end = Some(abs.max(prev.out_start.unwrap_or(abs))); }
        }
    }
    fn abs_cursor(&self) -> i64 { abs_cursor(&self.vt().term) }
    fn history_lines(&self, scrollback: usize, mb: f64) -> usize {
        // Teto em bytes alem de linhas: ~32 bytes por celula.
        let by_mem = (mb * 1_048_576.0 / (self.cols.max(1) as f64 * 32.0)) as usize;
        scrollback.min(by_mem.max(1000))
    }
}

/// Marcas depois de o historico perder `d` linhas do topo.
fn shift_marks(marks: &mut Vec<Mark>, d: i64) {
    let lost = i64::MIN / 2;
    marks.retain_mut(|k| {
        let open = k.out_start.is_some() && k.out_end.is_none();
        if k.prompt <= lost { return open; }
        k.prompt -= d;
        k.input = k.input.map(|(a, c)| (a - d, c)).filter(|(a, _)| *a >= 0);
        k.out_start = k.out_start.map(|a| (a - d).max(0));
        k.out_end = k.out_end.map(|a| a - d);
        if k.prompt >= 0 { return true; }
        if k.out_end.is_some_and(|e| e < 0) || !open { return false; }
        k.prompt = lost;
        true
    });
}

struct Tab {
    id: Id,
    title: String,
    root: Node,
    active: Id,
    zoomed: bool,
    floating: Option<Id>,
    float_visible: bool,
    float_prev: Id,
    color: String,
    /// Fixada: fica a esquerda, so com o icone, e nao fecha por engano.
    pinned: bool,
}

impl Tab {
    fn new(id: Id, title: &str) -> Tab {
        Tab { id, title: title.into(), root: Node::Leaf(id), active: id, zoomed: false, floating: None, float_visible: false, float_prev: id, color: String::new(), pinned: false }
    }
    fn has(&self, id: Id) -> bool { self.root.contains(id) || self.floating == Some(id) }
    fn all(&self) -> Vec<Id> { let mut v = self.root.leaves(); v.extend(self.floating); v }
}

struct Workspace { name: String, tabs: Vec<Tab>, active: usize }

struct ClientView { workspace: String, focused: bool }

#[derive(Clone, Serialize)]
struct Approval {
    id: u64,
    kind: String,
    text: String,
    pane: Id,
    #[serde(skip)]
    payload: String,
    #[serde(skip)]
    decided: Option<bool>,
}

pub struct Mux {
    panes: HashMap<Id, Pane>,
    workspaces: Vec<Workspace>,
    next: Id,
    size: (u16, u16),
    /// Celula da janela em pixels (cmd resize).
    cell: (f32, f32),
    clients: HashMap<String, ClientView>,
    cfg: Config,
    clipboard: (u64, String),
    events: Vec<(u64, Value)>,
    event_seq: u64,
    /// Central de avisos: o que apareceu (extensoes, agentes), lido ou nao.
    inbox: Inbox,
    /// Conversas com outros computadores (`duck msg`), pelo id.
    convs: HashMap<String, Conv>,
    /// Pedidos de conexao, convites, versoes vistas, relay.
    peers: PeerState,
    /// Loops "ate passar": pane do agente -> verificacao e voltas.
    loops: HashMap<Id, LoopRun>,
    approvals: Vec<Approval>,
    approval_seq: u64,
    secrets: Vec<regex::Regex>,
    /// Shells recuperados de um server anterior.
    recovered: usize,
    /// Nada vivo no start, mas ha checkpoint: a GUI oferece restaurar.
    resurrect: bool,
    light: bool,
    /// Historico de comandos de todos os panes (estilo atuin), em memoria e
    /// em history.jsonl.
    history: Vec<Value>,
    budget_warned: bool,
    /// Extensoes: rodam aqui, com ou sem janela aberta.
    ext: crate::ext::Host,
    /// Janelas assinando a tela agora.
    subs: usize,
    /// Abas fechadas (a mais recente no fim): Ctrl+Alt+T reabre.
    closed: Vec<(String, SavedTab)>,
    /// Picture-in-picture: o pane aparece pequeno no canto das outras abas.
    pip: Option<Id>,
    /// Arquivos mexidos por pasta de agente (git): pasta -> (arquivos, +, -, lista).
    changes: HashMap<String, Changes>,
}

#[derive(Clone, Default, Serialize)]
struct Changes { files: usize, add: i64, del: i64, list: Vec<(String, String, i64, i64)> }

pub struct Server {
    mux: Mutex<Mux>,
    gen: Mutex<u64>,
    cv: Condvar,
    tx: Sender<(Id, TE)>,
    sync: (Mutex<Option<Instant>>, Condvar),
}

impl Server {
    fn lock(&self) -> MutexGuard<'_, Mux> { self.mux.lock().unwrap_or_else(|e| e.into_inner()) }
    fn notify(&self) {
        *self.gen.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.cv.notify_all();
    }
}

impl Mux {
    fn theme(&self) -> &config::Theme {
        if self.light { self.cfg.theme_light.as_ref().unwrap_or(&self.cfg.theme) } else { &self.cfg.theme }
    }
}

// ------------------------------------------------------------------ cores

const FG: i64 = -1;
const BG: i64 = -2;
fn pal(i: u8) -> i64 { -10 - i as i64 }

fn idx256(i: u8) -> i64 {
    if i < 16 { return pal(i); }
    let (r, g, b) = if i < 232 {
        let i = i - 16;
        let c = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        (c(i / 36), c((i / 6) % 6), c(i % 6))
    } else {
        let v = 8 + (i - 232) * 10;
        (v, v, v)
    };
    ((r as i64) << 16) | ((g as i64) << 8) | b as i64
}

fn enc(c: AC) -> i64 {
    match c {
        AC::Spec(ARgb { r, g, b }) => ((r as i64) << 16) | ((g as i64) << 8) | b as i64,
        AC::Indexed(i) => idx256(i),
        AC::Named(n) => match n {
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => FG,
            NamedColor::Background => BG,
            NamedColor::Cursor => FG,
            n if (n as usize) < 16 => pal(n as u8),
            n => pal((n as usize - NamedColor::DimBlack as usize) as u8), // Dim* -> base
        },
    }
}

/// Texto vindo do app (titulo, notificacao) sem caracteres de controle: um
/// titulo com ESC viraria sequencia de escape no toast, no painel, no log.
pub fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control() && !('\u{80}'..='\u{9f}').contains(c)).take(max).collect()
}

// ------------------------------------------------------------------ panes

pub struct SpawnOpts {
    pub cwd: Option<String>,
    pub cmd: Option<Vec<String>>,
    pub domain: Option<String>,
    pub text: Option<String>,
    pub parent: Option<Id>,
}

impl SpawnOpts {
    fn shell() -> SpawnOpts { SpawnOpts { cwd: None, cmd: None, domain: None, text: None, parent: None } }
}

/// Scripts de shell integration ficam no perfil do usuario (o pwsh e o WSL
/// leem de la).
fn install_shell_scripts() {
    let d = proto::data_dir().join("shell");
    let _ = std::fs::create_dir_all(&d);
    let _ = std::fs::write(d.join("duck.ps1"), include_str!("shell/duck.ps1"));
    let _ = std::fs::write(d.join("duck.sh"), include_str!("shell/duck.sh").replace("\r\n", "\n"));
}

fn parse_argv(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(x) => Some(x.iter().filter_map(|s| s.as_str().map(String::from)).collect()),
        Value::String(s) if !s.is_empty() => Some(split_cmd(s)),
        _ => None,
    }
}

fn spawn_pane(srv: &Arc<Server>, m: &mut Mux, o: SpawnOpts) -> Result<Id, String> {
    let id = m.next;
    m.next += 1;
    let (cols, rows) = (m.size.0.max(2), m.size.1.max(2));

    let domain = o.domain.clone().unwrap_or_default();
    let mut argv: Vec<String> = match m.cfg.domains.iter().find(|d| d.name == domain) {
        Some(d) => d.cmd.clone(),
        None if !domain.is_empty() => return Err(format!("dominio desconhecido: {domain}")),
        None => Vec::new(),
    };
    // WSL: o cwd salvo e um caminho Linux; troca o `--cd ~` do dominio por ele.
    if let (Some(cwd), Some(i)) = (&o.cwd, argv.iter().position(|a| a == "--cd")) {
        if cwd.starts_with('/') && i + 1 < argv.len() { argv[i + 1] = cwd.clone(); }
    }
    let shell_only = o.cmd.as_ref().is_none_or(|c| c.is_empty());
    match &o.cmd {
        Some(c) if !c.is_empty() => argv.extend(c.iter().cloned()),
        _ if argv.is_empty() => argv = m.cfg.shell.clone(),
        _ => {}
    }
    // Shell integration automatica no pwsh (o -Command roda depois do profile,
    // entao embrulha o prompt do oh-my-posh).
    let exe0 = argv[0].to_lowercase();
    if m.cfg.shell_integration && shell_only && (exe0.contains("pwsh") || exe0.contains("powershell"))
        && !argv.iter().any(|a| ["-command", "-file", "-c", "-f"].contains(&a.to_lowercase().as_str())) {
        let script = proto::data_dir().join("shell").join("duck.ps1");
        argv.extend(["-NoExit".into(), "-Command".into(), format!(". '{}'", script.display())]);
    }
    let cwd = o.cwd.clone().filter(|c| cwd_local_ok(c))
        .or_else(|| m.cfg.cwd.clone())
        .unwrap_or_else(|| config::home().to_string_lossy().to_string());
    let token = proto::random_hex(16);
    // DUCK_BIN = o de console (CLI para agentes); o host roda no sem console.
    let exe = proto::current_exe().map_err(|e| e.to_string())?.to_string_lossy().to_string();
    let cli_exe = proto::current_exe().ok().map(|p| p.with_file_name(if cfg!(windows) { "duck.exe" } else { "duck" }))
        .filter(|p| p.is_file()).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| exe.clone());
    // Windows: PATH e variaveis do registro de agora, nao os de quando o server subiu.
    let fresh = if m.cfg.refresh_env { proto::fresh_env() } else { Vec::new() };
    let wslenv = fresh.iter().find(|(k, _)| k.eq_ignore_ascii_case("WSLENV")).map(|(_, v)| v.clone())
        .unwrap_or_else(|| std::env::var("WSLENV").unwrap_or_default());
    let mut env = vec![
        ("DUCK_PANE".to_string(), id.to_string()),
        ("DUCK_TOKEN".into(), token.clone()),
        ("DUCK_BIN".into(), cli_exe),
        ("TERM".into(), "xterm-256color".into()),
        ("TERM_PROGRAM".into(), "Duck".into()),
        ("COLORTERM".into(), "truecolor".into()),
        // WSL so recebe as variaveis listadas no WSLENV. As /w voltam do WSL
        // para o duck.exe do hook: distro e perfil do Claude de quem rodou `wsl`.
        ("WSLENV".into(), format!("{}{}DUCK_PANE:DUCK_TOKEN:TERM_PROGRAM:WSL_DISTRO_NAME/w:CLAUDE_CONFIG_DIR/w", wslenv, if wslenv.is_empty() { "" } else { ":" })),
    ];
    let ours: Vec<String> = env.iter().map(|(k, _)| k.to_uppercase()).collect();
    env.extend(fresh.into_iter().filter(|(k, _)| !ours.contains(&k.to_uppercase())));
    let user = std::env::var("USERNAME").unwrap_or_default().to_lowercase();
    let pipe = format!("duck-pty-{user}-{}", proto::random_hex(10));
    let spec = ptyhost::Spec { id, argv: argv.clone(), cwd: cwd.clone(), cols, rows, pipe: pipe.clone() };
    let spec_path = ptyhost::dir().join(format!("{id}-{}.spec", proto::random_hex(6)));
    std::fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).map_err(|e| e.to_string())?;
    let pid = proto::spawn_detached(&[exe, "ptyhost".into(), spec_path.to_string_lossy().to_string()], &env)
        .map_err(|e| format!("ptyhost: {e}"))?;
    let mut client = None;
    for _ in 0..150 {
        if let Ok(c) = ptyhost::connect(&pipe) { client = Some(c); break; }
        std::thread::sleep(Duration::from_millis(20));
    }
    let client = client.ok_or_else(|| format!("ptyhost nao respondeu ({})", argv[0]))?;
    attach(srv, m, id, client, Some(pid), PaneMeta {
        title: String::new(), cwd: o.cwd.unwrap_or(cwd), domain, cmd: o.cmd.unwrap_or_default(),
        agent: None, token, parent: o.parent, private: false, size: (cols, rows),
    }, o.text.as_deref(), cols, rows);
    emit(m, "pane-created", id);
    Ok(id)
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct PaneMeta {
    title: String,
    cwd: String,
    domain: String,
    cmd: Vec<String>,
    agent: Option<Agent>,
    token: String,
    parent: Option<Id>,
    private: bool,
    /// Tamanho do pane (colunas, linhas). O server seguinte refaz o terminal
    /// nesse tamanho antes de repetir a saida guardada: noutro, o texto embaralha.
    #[serde(default)]
    size: (u16, u16),
}

/// Term + estado do pane, sem o host (o attach liga as threads; os testes usam direto).
#[allow(clippy::too_many_arguments)]
fn new_pane(srv: &Arc<Server>, m: &Mux, id: Id, io: Sender<Io>, pid: Option<u32>, meta: PaneMeta, text: Option<&str>, cols: u16, rows: u16) -> Pane {
    let listener = Listener { pane: id, tx: srv.tx.clone() };
    let tcfg = TermConfig { scrolling_history: m.cfg.scrollback, osc52: Osc52::OnlyCopy, ..TermConfig::default() };
    let mut term = Term::new(tcfg, &Dims { cols: cols as usize, lines: rows as usize }, listener);
    let mut parser = ansi::Processor::new();
    // Restauracao de estado salvo: o texto aparece antes do prompt novo.
    if let Some(t) = text {
        parser.advance(&mut term, t.replace('\n', "\r\n").as_bytes());
        parser.advance(&mut term, b"\r\n\x1b[2m--- restaurado ---\x1b[0m\r\n");
    }
    let p = Pane {
        vt: Arc::new(Mutex::new({ let mut v = Vt::new(term, parser); v.gfx.cell = m.cell; v })), cache: RowCache::default(), tail: None, io, pid, title: meta.title, cwd: meta.cwd, domain: meta.domain, cmd: meta.cmd,
        agent: meta.agent, attention: false, last_output: Instant::now(), cols, rows, parent: meta.parent,
        token: meta.token, private: meta.private, marks: Vec::new(),
        ports: Default::default(), queue: Vec::new(), delivered_at: None, rec: None, marks_pending: false, reanchor: false, progress: None,
        mute_replies_until: Instant::now(), bell_at: None, secrets_seen: Default::default(), secrets_new: Vec::new(), reveal_until: None,
    };
    let lines = p.history_lines(m.cfg.scrollback, m.cfg.scrollback_mb);
    p.vt().term.set_options(TermConfig { scrolling_history: lines, osc52: Osc52::OnlyCopy, ..TermConfig::default() });
    p
}

/// Liga um host (novo ou recuperado) ao mux: Term, fila de escrita e leitora.
#[allow(clippy::too_many_arguments)]
fn attach(srv: &Arc<Server>, m: &mut Mux, id: Id, client: ptyhost::Client, pid: Option<u32>, meta: PaneMeta, text: Option<&str>, cols: u16, rows: u16) {
    let (tx, rx) = channel::<Io>();
    let mut input = client.input;
    // Escritora propria: um shell que nao le a entrada (paste gigante) nao
    // trava o mux esperando o pipe esvaziar.
    std::thread::spawn(move || {
        for msg in rx {
            let r = match msg {
                Io::Data(d) => ptyhost::write_frame(&mut input, ptyhost::T_DATA, &d),
                Io::Resize(c, r, cw, ch) => {
                    let px: Vec<u8> = cw.to_le_bytes().into_iter().chain(ch.to_le_bytes()).collect();
                    let _ = ptyhost::write_frame(&mut input, ptyhost::T_PIXELS, &px);
                    let mut b = c.to_le_bytes().to_vec();
                    b.extend(r.to_le_bytes());
                    ptyhost::write_frame(&mut input, ptyhost::T_RESIZE, &b)
                }
                Io::Kill => { let _ = ptyhost::write_frame(&mut input, ptyhost::T_KILL, &[]); return; }
            };
            if r.is_err() { return; }
        }
    });
    let p = new_pane(srv, m, id, tx, pid, meta, text, cols, rows);
    m.panes.insert(id, p);

    let s = srv.clone();
    let mut out = client.output;
    std::thread::spawn(move || {
        let mut code: i32 = 0;
        while let Ok((t, data)) = ptyhost::read_frame(&mut out) {
            if t == ptyhost::T_EXIT {
                if data.len() >= 4 { code = i32::from_le_bytes([data[0], data[1], data[2], data[3]]); }
                break;
            }
            if t != ptyhost::T_DATA && t != ptyhost::T_REPLAY { continue; }
            match std::panic::catch_unwind(AssertUnwindSafe(|| feed(&s, id, &data, t == ptyhost::T_REPLAY))) {
                Ok(false) => break,
                Ok(true) => {}
                Err(_) => proto::log(&format!("panic ao processar a saida do pane {id}")),
            }
            s.notify();
        }
        let mut m = s.lock();
        // Dominio com reconnect (ssh + tmux remoto): a conexao caiu, abre de
        // novo no mesmo lugar do layout; a sessao remota continua de onde estava.
        let reconnect = code != 0 && m.panes.get(&id).is_some_and(|p| m.cfg.domains.iter().any(|d| d.name == p.domain && d.reconnect));
        if reconnect {
            if let Err(e) = respawn_in_place(&s, &mut m, id) { proto::log(&format!("reconexao do pane {id}: {e}")); close_pane(&mut m, id); }
        } else {
            close_pane(&mut m, id);
        }
        drop(m);
        s.notify();
    });
}

fn respawn_in_place(srv: &Arc<Server>, m: &mut Mux, old: Id) -> Result<Id, String> {
    let p = m.panes.get(&old).ok_or("pane sumiu")?;
    let o = SpawnOpts {
        cwd: Some(p.cwd.clone()).filter(|c| !c.is_empty()), cmd: Some(p.cmd.clone()).filter(|c| !c.is_empty()),
        domain: Some(p.domain.clone()), parent: p.parent,
        text: Some(format!("{}\n\x1b[33m--- conexao caiu; reconectando ---\x1b[0m", pane_text(&p.vt().term, Some(30)))),
    };
    std::thread::sleep(Duration::from_secs(2));
    let new = spawn_pane(srv, m, o)?;
    for w in &mut m.workspaces {
        for t in &mut w.tabs {
            if t.root.replace(old, new) { if t.active == old { t.active = new; } if t.float_prev == old { t.float_prev = new; } }
            if t.floating == Some(old) { t.floating = Some(new); if t.active == old { t.active = new; } }
        }
    }
    m.panes.remove(&old);
    Ok(new)
}

/// Saida do shell -> parser, intercalando os OSC que o alacritty ignora
/// (7 = pasta, 9/777 = notificacao, 133 = blocos de comando) na posicao certa.
/// Saida comum (sem OSC de interesse nem marcas pendentes) e parseada so com
/// o lock do pane: o Mux fica livre para os frames e os outros panes.
fn feed(srv: &Arc<Server>, id: Id, data: &[u8], replay: bool) -> bool {
    let ports: Vec<u16> = if replay { Vec::new() } else { scan_ports(data) };
    let events = osc_events(data);
    let mut m = srv.lock();
    let Some(p) = m.panes.get_mut(&id) else { return false };
    for port in ports { if p.ports.len() < 12 { p.ports.insert(port); } }
    if !events.is_empty() || (!replay && p.marks_pending) { return feed_marks(srv, m, id, data, replay, events); }
    if replay { p.mute_replies_until = Instant::now() + Duration::from_millis(800); }
    record(p, data);
    let vt = p.vt.clone();
    drop(m);
    let (lost, deadline, replies) = {
        let mut g = lock_vt(&vt);
        let lost = g.advance(data);
        (lost, g.parser.sync_timeout().sync_timeout(), g.take_replies())
    };
    if let Some(d) = deadline { sync_at(srv, d); }
    let mut m = srv.lock();
    if let Some(p) = m.panes.get_mut(&id) {
        if lost > 0 { p.history_shrank(lost); }
        if !replies.is_empty() && !replay && Instant::now() >= p.mute_replies_until { p.write(&replies); }
        if !replay { p.last_output = Instant::now(); }
    }
    true
}

/// Portas locais vistas na saida (localhost:3000).
fn scan_ports(data: &[u8]) -> Vec<u16> {
    static PORT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // Sem ':' nao tem porta: pula o regex (e a copia lossy) na maioria dos pedacos.
    if !data.contains(&b':') { return Vec::new(); }
    let re = PORT.get_or_init(|| regex::Regex::new(r"(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1?\]):(\d{2,5})\b").unwrap());
    re.captures_iter(&String::from_utf8_lossy(data)).filter_map(|c| c[1].parse::<u16>().ok()).collect()
}

/// Gravacao asciinema em andamento: a saida vai para o .cast.
fn record(p: &mut Pane, data: &[u8]) {
    if let Some((f, t0, _)) = p.rec.as_mut() {
        let text = String::from_utf8_lossy(data);
        let line = json!([t0.elapsed().as_secs_f64(), "o", config::screen_secrets().replace_all(&text, "***")]);
        let _ = writeln!(f, "{line}");
    }
}

/// Fim de quadro do synchronized output (DEC 2026): o flusher solta a tela se
/// o fim nao vier ate la.
fn sync_at(srv: &Server, deadline: Instant) {
    let (lock, cv) = &srv.sync;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none_or(|d| deadline < d) { *g = Some(deadline); cv.notify_one(); }
}

/// Feed com OSC de interesse ou marcas pendentes: tudo com o Mux (as marcas
/// pegam a posicao do cursor no meio do pedaco).
fn feed_marks(srv: &Arc<Server>, mut m: MutexGuard<'_, Mux>, id: Id, data: &[u8], replay: bool, events: Vec<(usize, Osc)>) -> bool {
    let notify_secs = m.cfg.notify_command_secs;
    let seen = is_seen(&m, id);
    let Some(p) = m.panes.get_mut(&id) else { return false };
    if replay { p.mute_replies_until = Instant::now() + Duration::from_millis(800); }
    // Chegou saida nova (ex.: o eco do que o usuario digita) depois do prompt
    // ter sossegado: fixa as marcas pendentes antes de o cursor andar.
    if !replay { p.resolve_marks(); }
    record(p, data);
    let mut pos = 0;
    let mut finished: Option<u64> = None;
    let mut done_cmd: Option<Value> = None;
    let mut had_prompt_marks = false;
    let mut agent_osc: Vec<AgentOsc> = Vec::new();
    for (end, ev) in events {
        p.advance(&data[pos..end]);
        pos = end;
        match ev {
            Osc::Cwd(c) => p.cwd = c,
            Osc::Notify => if !seen && !replay { p.attention = true },
            Osc::Progress(st, v) => p.progress = (st != 0).then_some((st, v)),
            // O replay e saida velha: o estado de agora nao vem dele.
            Osc::Agent(a) => if !replay { agent_osc.push(a) },
            Osc::Prompt => {
                had_prompt_marks = true;
                // Prompt novo = nenhum app no controle. Um TUI que saiu sem
                // desligar o mouse (ex.: claude) faria o clique virar texto no shell.
                p.advance(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l");
                let abs = p.abs_cursor();
                if p.marks.last().is_none_or(|k| k.prompt != abs) {
                    p.marks.push(Mark { prompt: abs, ..Default::default() });
                    if p.marks.len() > 1000 { p.marks.remove(0); }
                }
            }
            Osc::InputStart => {
                had_prompt_marks = true;
                let (abs, col) = { let g = p.vt(); (abs_cursor(&g.term), g.term.grid().cursor.point.column.0) };
                if let Some(k) = p.marks.last_mut() { if k.out_start.is_none() { k.input = Some((abs, col)); } }
            }
            Osc::CmdStart => {
                if p.marks_pending { p.last_output = Instant::now() - Duration::from_millis(100); p.resolve_marks(); }
                // pwsh marca ainda na linha digitada; bash/zsh ja na linha
                // seguinte (coluna 0): a saida comeca ali mesmo.
                let (abs, at_line_start) = { let g = p.vt(); (abs_cursor(&g.term), g.term.grid().cursor.point.column.0 == 0) };
                let out_start = if at_line_start { abs } else { abs + 1 };
                let input = p.marks.last().and_then(|k| k.input);
                let command = input.map(|(ia, col)| typed_text(&p.vt().term, ia, col, out_start)).unwrap_or_default();
                if let Some(k) = p.marks.last_mut() { k.out_start = Some(out_start); k.started = Some(Instant::now()); k.command = command; }
            }
            Osc::CmdEnd(code) => {
                had_prompt_marks = true;
                let abs = p.abs_cursor();
                if let Some(k) = p.marks.last_mut() {
                    if k.out_start.is_some() && k.exit.is_none() {
                        k.exit = Some(code);
                        k.out_end = Some(abs);
                        k.dur_ms = k.started.map(|s| s.elapsed().as_millis() as u64);
                        if !replay && notify_secs > 0 && k.dur_ms.unwrap_or(0) >= notify_secs * 1000 { finished = k.dur_ms; }
                        if !replay && !k.command.is_empty() && !p.private {
                            done_cmd = Some(json!({"ts": now_secs(), "cmd": k.command, "cwd": p.cwd, "exit": code,
                                "ms": k.dur_ms, "pane": id, "domain": p.domain}));
                        }
                    }
                }
            }
        }
    }
    p.advance(&data[pos..]);
    if !replay { p.last_output = Instant::now(); }
    // Marcas novas (ou resize esperando o repaint): um frame depois do silencio
    // fixa as posicoes.
    if (had_prompt_marks || p.marks_pending) && !replay {
        p.marks_pending = true;
        let s2 = srv.clone();
        later(Duration::from_millis(60), move || s2.notify());
    }
    // Synchronized output (DEC 2026): o parser segura a tela ate o fim do
    // quadro; se o fim nao vier, o flusher solta no timeout.
    let deadline = p.vt().parser.sync_timeout().sync_timeout();
    if let Some(d) = deadline { sync_at(srv, d); }
    if let Some(h) = done_cmd {
        let line = scrub(&m, h.to_string());
        let path = proto::data_dir().join("history.jsonl");
        if std::fs::metadata(&path).map(|x| x.len() > 8 << 20).unwrap_or(false) {
            let _ = std::fs::rename(&path, proto::data_dir().join("history.jsonl.1"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) { let _ = writeln!(f, "{line}"); }
        m.history.push(serde_json::from_str(&line).unwrap_or(h));
        if m.history.len() > 50_000 { m.history.drain(..10_000); }
    }
    for a in agent_osc {
        set_state(&mut m, id, &a.state, a.app.as_deref(), "osc");
        if let Some(ag) = m.panes.get_mut(&id).and_then(|p| p.agent.as_mut()) { if a.msg.is_some() { ag.msg = a.msg; } }
    }
    let Some(p) = m.panes.get_mut(&id) else { return true };
    if let Some(ms) = finished {
        if !seen { p.attention = true; }
        emit(&mut m, "command-finished", id);
        if let Some(e) = m.events.last_mut() { e.1["duration_ms"] = json!(ms); }
    }
    true
}

/// Fila de acoes atrasadas numa thread so (antes, uma thread por pedaco de
/// saida so para dormir). Vazia, a thread dorme no condvar: nada de polling.
type Job = Box<dyn FnOnce() + Send>;
static LATER: Mutex<Vec<(Instant, Job)>> = Mutex::new(Vec::new());
static LATER_CV: Condvar = Condvar::new();

fn later(d: Duration, f: impl FnOnce() + Send + 'static) {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| { std::thread::spawn(later_loop); });
    LATER.lock().unwrap_or_else(|e| e.into_inner()).push((Instant::now() + d, Box::new(f)));
    LATER_CV.notify_one();
}

fn later_loop() {
    let mut g = LATER.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let now = Instant::now();
        // A de prazo mais antigo primeiro: acordando atrasado (maquina
        // carregada) varias venceram, e a ordem da lista nao e a do prazo.
        if let Some(i) = g.iter().enumerate().filter(|(_, (t, _))| *t <= now).min_by_key(|(_, (t, _))| *t).map(|(i, _)| i) {
            let (_, f) = g.swap_remove(i);
            drop(g);
            f();
            g = LATER.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }
        g = match g.iter().map(|(t, _)| *t).min() {
            None => LATER_CV.wait(g).unwrap_or_else(|e| e.into_inner()),
            Some(t) => LATER_CV.wait_timeout(g, t - now).unwrap_or_else(|e| e.into_inner()).0,
        };
    }
}

enum Osc { Cwd(String), Notify, Progress(u8, u8), Prompt, InputStart, CmdStart, CmdEnd(i32), Agent(AgentOsc) }

/// OSC 7501: o programa do pane diz o proprio estado de agente.
/// `ESC ] 7501 ; state=working ; app=aider ; msg=lendo arquivos BEL`.
#[derive(Debug, PartialEq)]
struct AgentOsc { state: String, app: Option<String>, msg: Option<String> }

/// Corpo depois de "7501;". `msg=` vai ate o fim (pode ter ';').
fn parse_agent_osc(body: &str) -> Option<AgentOsc> {
    let (mut state, mut app, mut msg) = (None, None, None);
    let mut rest = body;
    while !rest.is_empty() {
        let (part, tail) = rest.split_once(';').unwrap_or((rest, ""));
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        match k.trim() {
            "msg" => { msg = Some(clean(rest.split_once('=').map(|x| x.1).unwrap_or(""), 200)); break; }
            "state" => state = Some(v.trim().to_lowercase()),
            "app" => app = Some(clean(v.trim(), 40)),
            _ => {}
        }
        rest = tail;
    }
    let state = state.filter(|s| ["working", "blocked", "done", "idle", "none"].contains(&s.as_str()))?;
    Some(AgentOsc { state, app: app.filter(|a| !a.is_empty()), msg: msg.filter(|m| !m.trim().is_empty()) })
}

/// Acha os OSC de interesse e devolve (fim da sequencia, evento).
/// ponytail: sequencia partida entre dois reads se perde; o shell reemite a
/// cada prompt, entao no pior caso um bloco fica sem marca.
fn osc_events(data: &[u8]) -> Vec<(usize, Osc)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] == 0x1b && data[i + 1] == b']' {
            let start = i + 2;
            let mut j = start;
            let mut end = None;
            while j < data.len() {
                if data[j] == 0x07 { end = Some((j, j + 1)); break; }
                if data[j] == 0x1b && j + 1 < data.len() && data[j + 1] == b'\\' { end = Some((j, j + 2)); break; }
                j += 1;
            }
            let Some((body_end, seq_end)) = end else { break };
            let body = String::from_utf8_lossy(&data[start..body_end]);
            let ev = if let Some(url) = body.strip_prefix("7;") {
                let path = url.strip_prefix("file://").map(|u| u.find('/').map(|k| &u[k..]).unwrap_or(u)).unwrap_or(url);
                let mut path = percent_decode(path);
                // file://host/C:/x -> C:/x
                if path.len() > 2 && path.as_bytes()[0] == b'/' && path.as_bytes()[2] == b':' { path.remove(0); }
                (!path.is_empty()).then(|| Osc::Cwd(clean(&path, 1024)))
            } else if let Some(r) = body.strip_prefix("9;4;") {
                // Barra de progresso (ConEmu/Windows Terminal): 9;4;estado;pct. 0 = some.
                let mut it = r.split(';');
                let st = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0u8);
                let pct = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0u8);
                Some(Osc::Progress(st, pct.min(100)))
            } else if let Some(r) = body.strip_prefix("7501;") {
                parse_agent_osc(r).map(Osc::Agent)
            } else if body.starts_with("9;") || body.starts_with("777;notify") {
                Some(Osc::Notify)
            } else if let Some(k) = body.strip_prefix("133;") {
                match k.as_bytes().first() {
                    Some(b'A') => Some(Osc::Prompt),
                    Some(b'B') => Some(Osc::InputStart),
                    Some(b'C') => Some(Osc::CmdStart),
                    Some(b'D') => Some(Osc::CmdEnd(k.split(';').nth(1).and_then(|c| c.trim().parse().ok()).unwrap_or(0))),
                    _ => None,
                }
            } else { None };
            if let Some(ev) = ev { out.push((seq_end, ev)); }
            i = seq_end;
        } else {
            i += 1;
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) { out.push(v); i += 3; continue; }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn close_pane(m: &mut Mux, id: Id) {
    if m.pip == Some(id) { m.pip = None; }
    // Ultimo pane da aba: guarda a aba (pasta, comando, sessao do agente)
    // para reabrir depois.
    let last = m.workspaces.iter().find_map(|w| w.tabs.iter().find(|t| matches!(t.root, Node::Leaf(x) if x == id)).map(|t| (w.name.clone(), t)));
    if let Some((ws, t)) = last {
        if m.panes.contains_key(&id) {
            let saved = SavedTab { title: t.title.clone(), zoomed: false, active: 0, root: save_node(m, &t.root), color: t.color.clone(), pinned: t.pinned };
            m.closed.push((ws, saved));
            if m.closed.len() > 20 { m.closed.remove(0); }
        }
    }
    if let Some(p) = m.panes.remove(&id) {
        let _ = p.io.send(Io::Kill);
        emit(m, "pane-closed", id);
    }
    let mut orphans = Vec::new();
    for ws in &mut m.workspaces {
        for t in &mut ws.tabs {
            if t.floating == Some(id) {
                t.floating = None;
                t.float_visible = false;
                if t.active == id { t.active = if t.root.contains(t.float_prev) { t.float_prev } else { t.root.leaves()[0] }; }
                continue;
            }
            if t.root.contains(id) {
                t.zoomed = false;
                if let Some(r) = t.root.clone().remove(id) {
                    t.root = r;
                    if t.active == id { t.active = t.root.leaves()[0]; }
                } else {
                    orphans.extend(t.floating); // aba fechou: o flutuante dela vai junto
                    t.active = 0; // marca a aba para remocao
                }
            }
        }
        ws.tabs.retain(|t| t.active != 0);
        if ws.active >= ws.tabs.len() { ws.active = ws.tabs.len().saturating_sub(1); }
    }
    // Workspace sem abas some (o "default" volta sozinho no proximo frame).
    m.workspaces.retain(|w| !w.tabs.is_empty());
    for o in orphans { if let Some(p) = m.panes.remove(&o) { let _ = p.io.send(Io::Kill); } }
}

fn line_text(term: &Term<Listener>, line: i32) -> String {
    let row = &term.grid()[Line(line)];
    let mut s = String::new();
    for c in 0..term.columns() {
        let cell = &row[Column(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) { continue; }
        s.push(if cell.c == '\t' { ' ' } else { cell.c });
    }
    s.trim_end().to_string()
}

fn pane_text(term: &Term<Listener>, last: Option<usize>) -> String {
    let top = term.topmost_line().0;
    let bottom = term.bottommost_line().0;
    let mut lines: Vec<String> = (top..=bottom).map(|l| line_text(term, l)).collect();
    while lines.last().is_some_and(|l| l.is_empty()) { lines.pop(); }
    if let Some(n) = last { let k = lines.len().saturating_sub(n); lines.drain(..k); }
    lines.join("\n")
}

/// Linhas absolutas [a, b) como texto.
fn abs_text(t: &Term<Listener>, a: i64, b: i64) -> String {
    let h = t.history_size() as i64;
    let top = t.topmost_line().0 as i64;
    let bottom = t.bottommost_line().0 as i64;
    let mut v: Vec<String> = (a..b).map(|abs| abs - h).filter(|l| *l >= top && *l <= bottom)
        .map(|l| line_text(t, l as i32)).collect();
    while v.last().is_some_and(|l| l.is_empty()) { v.pop(); }
    v.join("\n")
}

/// Texto digitado: da coluna do 133;B ate antes da saida (linhas absolutas).
fn typed_text(t: &Term<Listener>, input_abs: i64, col: usize, out_start: i64) -> String {
    let h = t.history_size() as i64;
    let mut parts = Vec::new();
    for abs in input_abs..out_start.max(input_abs + 1) {
        let l = abs - h;
        if l < t.topmost_line().0 as i64 || l > t.bottommost_line().0 as i64 { continue; }
        let t = line_text(t, l as i32);
        let t = if abs == input_abs { t.chars().skip(col).collect::<String>() } else { t };
        parts.push(t.trim().to_string());
    }
    parts.join(" ").trim().chars().take(2000).collect()
}

fn load_history() -> Vec<Value> {
    let mut v: Vec<Value> = std::fs::read_to_string(proto::data_dir().join("history.jsonl")).unwrap_or_default()
        .lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let n = v.len().saturating_sub(50_000);
    v.drain(..n);
    v
}

/// Entrega um texto ao agente como se fosse colado e aperta Enter: varias
/// linhas chegam inteiras (bracketed paste) e o Enter vai depois do paste.
const PEER_MAX_TEXT: usize = 16_000;

#[derive(Default)]
struct Conv { peer: String, remote_pane: Option<Id>, local_pane: Option<Id>, hops: u32 }

/// Agente parado recebe ja; trabalhando, quando parar.
/// Entrega agora se o agente esta parado e nada espera na fila (a ordem vale);
/// senao enfileira. true = entregou.
fn queue_or_deliver(p: &mut Pane, text: String) -> bool {
    if p.queue.is_empty() && p.ready_for_msg() { deliver(p, &text); true } else { p.queue.push(text); false }
}

/// Pane que o usuario esta olhando (janela focada primeiro).
fn front_pane(m: &Mux) -> Option<Id> {
    let mut cs: Vec<&ClientView> = m.clients.values().collect();
    cs.sort_by_key(|c| !c.focused);
    cs.iter().find_map(|c| m.workspaces.iter().find(|w| w.name == c.workspace).and_then(|w| w.tabs.get(w.active)).map(|t| t.active))
}

/// Estado dos computadores pareados que so existe em memoria.
#[derive(Default)]
struct PeerState {
    /// Pedidos de conexao feitos daqui esperando o outro aceitar: chave do
    /// outro -> (endereco usado, desde quando).
    pending_out: HashMap<String, (String, Instant)>,
    /// Convites validos (`duck peer invite`): codigo -> vale ate.
    invites: HashMap<String, Instant>,
    /// O que cada pareado disse por ultimo (versao, quando).
    seen: HashMap<String, Value>,
    /// Conversas encerradas pelo usuario daqui: nao aceitam mais mensagens.
    closed: HashSet<String>,
    /// Estado da conexao com o relay, para o painel.
    relay: Arc<Mutex<String>>,
}

/// Maior arquivo aceito de outro computador.
const PEER_MAX_FILE: usize = 64 << 20;

/// Escuta outros computadores (`peer = { listen = 'ip:porta' }`). O que vem
/// cifrado (Noise, ver secure.rs) passa por `secure_req`; texto puro so ping
/// e pareados antigos (ate 0.1.8) com token.
fn peer_listen(srv: Arc<Server>, l: std::net::TcpListener, addr: String) {
    proto::log(&format!("peers: escutando em {addr}"));
    for s in l.incoming().flatten() {
        let srv = srv.clone();
        std::thread::spawn(move || peer_conn(&srv, s, false));
    }
}

/// Uma conexao de outro Duck (direta ou entregue pelo relay).
fn peer_conn(srv: &Arc<Server>, mut s: std::net::TcpStream, via_relay: bool) {
    use std::io::Read;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let ip = if via_relay { String::new() } else { s.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default() };
    let mut first = [0u8; 1];
    let secure = matches!(s.peek(&mut first), Ok(1) if first[0] == crate::secure::MAGIC[0]);
    if !secure { return peer_conn_legacy(srv, s, &ip); }
    let mut magic = vec![0u8; crate::secure::MAGIC.len()];
    if s.read_exact(&mut magic).is_err() || magic != crate::secure::MAGIC { return; }
    let mut c = match crate::secure::Chan::accept(s) {
        Ok(c) => c,
        Err(e) => { proto::log(&format!("peers: handshake com {}: {e}", if ip.is_empty() { "relay" } else { &ip })); return; }
    };
    c.set_timeout(Duration::from_secs(120));
    let req = match c.recv_json() { Ok(v) => v, Err(e) => { proto::log(&format!("peers: {e}")); return; } };
    // Celular (docs/MOBILE.md): mensagens com `op`, sessao longa.
    if req.get("op").is_some() { return mobile::conn(srv, c, req); }
    let key = c.remote().to_string();
    let confirm = c.confirm();
    let out = secure_req(srv, &req, &ip, &key, &confirm, via_relay).unwrap_or_else(|e| json!({"ok": false, "error": e}));
    let _ = c.send_json(&out);
}

/// Pedido cifrado. `key`: chave publica de quem mandou (do handshake).
fn secure_req(srv: &Arc<Server>, v: &Value, ip: &str, key: &str, confirm: &str, via_relay: bool) -> Result<Value, String> {
    if v["ping"].as_u64() == Some(1) { return Ok(ping_info(srv)); }
    let who = { let m = srv.lock(); crate::peer::name_by_key(&m.cfg.peers, key) };
    if v["pair"].as_u64() == Some(1) { return pair_in(srv, v, ip, key, confirm, who, via_relay); }
    if v["pair_status"].as_u64() == Some(1) { return Ok(pair_status_in(srv, key, who.is_some())); }
    if v["pair_done"].as_u64() == Some(1) { return pair_done_in(srv, v, ip, key, via_relay); }
    let Some(who) = who else {
        proto::log(&format!("peers: chave desconhecida de {}", if ip.is_empty() { "relay" } else { ip }));
        std::thread::sleep(Duration::from_millis(500));
        return Err("este computador nao esta pareado la: conecte de novo (painel Computadores)".into());
    };
    learn(srv, &who, v, ip, via_relay);
    if v["msg"].as_u64() == Some(1) { return peer_in(srv, v, &who); }
    if v["sessions"].as_u64() == Some(1) { return Ok(sessions_out(&srv.lock())); }
    if v["file"].as_u64() == Some(1) { return file_in(srv, v, &who); }
    if v["callback"].as_u64() == Some(1) { return Ok(callback_in(v, ip)); }
    if v["hello"].as_u64() == Some(1) { return Ok(ping_info(srv)); }
    Err("pedido desconhecido (versao diferente do Duck?)".into())
}

/// Conexao em texto puro: ping e pareados antigos (sem chave) com token.
fn peer_conn_legacy(srv: &Arc<Server>, s: std::net::TcpStream, ip: &str) {
    use std::io::{BufRead, Read, Write};
    let mut line = String::new();
    let _ = std::io::BufReader::new((&s).take(64 * 1024)).read_line(&mut line);
    let res = match serde_json::from_str::<Value>(&line) {
        Err(e) => Err(format!("json: {e}")),
        Ok(v) if v["ping"].as_u64() == Some(1) => Ok(ping_info(srv)),
        Ok(v) if v["pair"].as_u64() == Some(1) || v["pair_done"].as_u64() == Some(1) =>
            Err(format!("este Duck ({}) so conecta com criptografia: atualize o Duck dai (duck update)", crate::peer::VERSION)),
        Ok(v) => {
            let mine = crate::peer::legacy_token().unwrap_or_default();
            if mine.is_empty() || !same(mine.as_bytes(), v["token"].as_str().unwrap_or("").as_bytes()) {
                proto::log(&format!("peers: token errado de {ip}"));
                std::thread::sleep(Duration::from_millis(500));
                Err("token errado ou conexao sem criptografia recusada: pareie de novo".into())
            } else {
                // Quem mandou: pareado antigo (sem chave) com esse IP.
                let from = {
                    let m = srv.lock();
                    m.cfg.peers.iter().filter(|(n, _)| crate::peer::key_of(n).is_none())
                        .find(|(_, a)| crate::peer::split_addrs(a).iter().any(|x| x.rsplit_once(':').map(|h| h.0) == Some(ip)))
                        .map(|(n, _)| n.clone())
                };
                match from { Some(f) => peer_in(srv, &v, &f), None => Err("token sem pareado antigo neste IP: pareie de novo".into()) }
            }
        }
    };
    let out = res.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    let _ = (&s).write_all(format!("{out}\n").as_bytes());
}

fn ping_info(srv: &Arc<Server>) -> Value {
    let name = srv.lock().cfg.peer_name.clone();
    proto::ok(json!({"name": name, "version": crate::peer::VERSION, "os": std::env::consts::OS, "key": crate::secure::my_key()}))
}

/// Comparacao em tempo constante (o token nao vaza pelo tempo de resposta).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |x, (p, q)| x | (p ^ q)) == 0
}

/// Releitura da config depois de gravar um peer (o mesmo que o comando reload).
fn reload_cfg(m: &mut Mux) {
    m.cfg = config::load_config().0;
    m.secrets = m.cfg.secret_patterns.iter().filter_map(|r| regex::Regex::new(r).ok()).collect();
}

/// "ip:porta" com IPv6 entre colchetes.
fn join_ip(ip: &str, port: u64) -> String {
    if ip.contains(':') { format!("[{ip}]:{port}") } else { format!("{ip}:{port}") }
}

/// Enderecos de volta de quem pediu: o IP de onde veio (nao o que ele diz)
/// com a porta que ele informou, e o relay dele.
fn return_addrs(v: &Value, ip: &str, via_relay: bool) -> Vec<String> {
    let direct = (!via_relay && !ip.is_empty()).then(|| join_ip(ip, v["port"].as_u64().unwrap_or(crate::peer::DEFAULT_PORT as u64)));
    let mut out: Vec<String> = direct.into_iter().collect();
    if let Some(r) = v["relay"].as_str().map(str::trim).filter(|r| !r.is_empty()) { out.push(format!("relay:{r}")); }
    out
}

/// Pareado falou: guarda a versao e aprende o endereco de onde veio, se for
/// novo (DHCP mudou, outra rede). Vai para o fim: os que ja funcionam vem antes.
fn learn(srv: &Arc<Server>, who: &str, v: &Value, ip: &str, via_relay: bool) {
    let mut m = srv.lock();
    m.peers.seen.insert(who.to_string(), json!({"version": v["version"], "at": now_secs()}));
    if via_relay || ip.is_empty() { return; }
    let Some(port) = v["port"].as_u64() else { return };
    let addr = join_ip(ip, port);
    let mut list = m.cfg.peers.iter().find(|(n, _)| n == who).map(|(_, a)| crate::peer::split_addrs(a)).unwrap_or_default();
    if list.contains(&addr) { return; }
    let at = list.iter().position(|a| a.starts_with("relay:")).unwrap_or(list.len());
    list.insert(at, addr.clone());
    // Lista curta: tentativa em endereco morto custa segundos.
    while list.len() > 6 { if let Some(i) = list.iter().rposition(|a| !a.starts_with("relay:")) { list.remove(i); } else { break; } }
    if crate::peer::save_addrs(who, &list).is_ok() {
        reload_cfg(&mut m);
        proto::log(&format!("peers: {who} tambem em {addr}"));
    }
}

/// Pedido de conexao. Convite valido: aceita na hora. Senao o usuario daqui
/// decide vendo o numero de confirmacao (o mesmo da tela de quem pediu).
fn pair_in(srv: &Arc<Server>, v: &Value, ip: &str, key: &str, confirm: &str, who: Option<String>, via_relay: bool) -> Result<Value, String> {
    let name = crate::peer::clean_name(v["from"].as_str().unwrap_or(""));
    let mut m = srv.lock();
    let me = m.cfg.peer_name.clone();
    if key == crate::secure::my_key() { return Err("e este mesmo computador".into()); }
    // Ja pareados (pedido repetido, ou o outro perdeu o aceite): confirma.
    if who.is_some() { return Ok(proto::ok(json!({"accepted": true, "name": me}))); }
    let addrs = return_addrs(v, ip, via_relay);
    if addrs.is_empty() { return Err("sem caminho de volta: ligue a escuta ou um relay no painel Computadores".into()); }
    let invite = v["invite"].as_str().unwrap_or("").trim().to_lowercase();
    if !invite.is_empty() {
        let ok = m.peers.invites.remove(&invite).is_some_and(|until| Instant::now() < until);
        if !ok {
            proto::log(&format!("peers: convite invalido de {name}"));
            std::thread::sleep(Duration::from_millis(500));
            return Err("convite invalido, ja usado ou vencido: peca outro".into());
        }
        let n = crate::peer::free_name(&m.cfg.peers, &name, key);
        crate::peer::save(&n, &addrs, key)?;
        reload_cfg(&mut m);
        proto::log(&format!("peers: {n} ({}) conectado pelo convite", addrs.join(",")));
        m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("{n} conectado"), "body": format!("Usou um convite deste computador. duck msg {n} \"...\" ja funciona."), "color": "done"}));
        srv.notify();
        return Ok(proto::ok(json!({"accepted": true, "name": me})));
    }
    // Um pedido por chave e no maximo 3 esperando: a rede nao enche a tela.
    let pend: Vec<&Approval> = m.approvals.iter().filter(|a| a.kind == "pair" && a.decided.is_none()).collect();
    if pend.iter().any(|a| serde_json::from_str::<Value>(&a.payload).is_ok_and(|p| p["key"] == key)) {
        return Ok(proto::ok(json!({"approval": true, "name": me})));
    }
    if pend.len() >= 3 { return Err("pedidos demais esperando resposta: tente daqui a pouco".into()); }
    let shown = if via_relay { "pelo relay".to_string() } else { addrs[0].clone() };
    let payload = json!({"name": name, "addrs": addrs, "key": key}).to_string();
    ask(&mut m, "pair", 0, format!("{name} ({shown}) quer se conectar com este computador.\nNúmero de confirmação: {confirm}\nSó aceite se for o mesmo número que aparece na tela de {name}."), payload);
    m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("{name} quer se conectar"), "body": format!("Número de confirmação: {confirm}. Aceite no aviso ou no painel Computadores."), "color": "working"}));
    srv.notify();
    Ok(proto::ok(json!({"approval": true, "name": me})))
}

fn pair_status_in(srv: &Arc<Server>, key: &str, paired: bool) -> Value {
    let m = srv.lock();
    let me = m.cfg.peer_name.clone();
    let mut v = json!({"accepted": paired, "name": me});
    if paired && !m.cfg.peer_relay.is_empty() { v["relay"] = json!(m.cfg.peer_relay); }
    let waiting = !paired && m.approvals.iter().any(|a| a.kind == "pair" && a.decided.is_none()
        && serde_json::from_str::<Value>(&a.payload).is_ok_and(|p| p["key"] == key));
    v["waiting"] = json!(waiting);
    proto::ok(v)
}

/// O usuario aceitou: guarda o outro e avisa ele (`pair_done`). Se o aviso
/// nao chega (firewall, NAT), o outro descobre ao consultar (`pair_status`),
/// e o usuario daqui fica sabendo.
fn pair_accept(srv: &Arc<Server>, m: &mut Mux, payload: &str) -> Result<String, String> {
    let p: Value = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    let key = p["key"].as_str().unwrap_or("").to_string();
    let addrs: Vec<String> = p["addrs"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect();
    let name = crate::peer::free_name(&m.cfg.peers, p["name"].as_str().unwrap_or("duck"), &key);
    crate::peer::save(&name, &addrs, &key)?;
    reload_cfg(m);
    let mut req = json!({"pair_done": 1, "from": m.cfg.peer_name, "version": crate::peer::VERSION});
    if !m.cfg.peer_listen.is_empty() { req["port"] = json!(crate::peer::port_of(&m.cfg.peer_listen)); }
    if !m.cfg.peer_relay.is_empty() { req["relay"] = json!(m.cfg.peer_relay); }
    let (srv, n) = (srv.clone(), name.clone());
    std::thread::spawn(move || {
        let mut errs = vec![];
        for a in &addrs {
            match crate::peer::open(a, Some(&key)).and_then(|mut c| c.call(&req)) {
                Ok(v) if v["ok"].as_bool() == Some(true) => { proto::log(&format!("peers: {n} ({a}) avisado do aceite")); return; }
                Ok(v) => errs.push(format!("{a}: {}", v["error"].as_str().unwrap_or("recusou"))),
                Err(e) => errs.push(format!("{a}: {e}")),
            }
        }
        let e = errs.join(" · ");
        proto::log(&format!("peers: {n} nao recebeu o aceite: {e}"));
        let mut m = srv.lock();
        m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("{n} conectado, mas sem caminho de volta"),
            "body": format!("Não consegui abrir conexão até {n} ({e}). Ele termina a conexão sozinho ao consultar, mas mensagens daqui para lá vão falhar: veja Computadores > {n} > Diagnosticar."),
            "color": "blocked"}));
        srv.notify();
    });
    Ok(name)
}

/// Quem aceitou o nosso pedido avisa. So vale se o pedido saiu daqui.
fn pair_done_in(srv: &Arc<Server>, v: &Value, ip: &str, key: &str, via_relay: bool) -> Result<Value, String> {
    let mut m = srv.lock();
    let Some((addr, _)) = m.peers.pending_out.remove(key) else { return Err("nenhum pedido daqui para esse computador".into()) };
    let name = crate::peer::free_name(&m.cfg.peers, &crate::peer::clean_name(v["from"].as_str().unwrap_or("")), key);
    let mut addrs = vec![addr];
    for a in return_addrs(v, ip, via_relay) { if !addrs.contains(&a) { addrs.push(a); } }
    crate::peer::save(&name, &addrs, key)?;
    reload_cfg(&mut m);
    proto::log(&format!("peers: {name} aceitou a conexao"));
    m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("{name} aceitou a conexão"), "body": format!("duck msg {name} \"...\" já funciona."), "color": "done"}));
    srv.notify();
    Ok(proto::ok(json!({})))
}

/// Consulta os pedidos feitos daqui (a cada 3 s, ate 15 min): fecha o
/// pareamento mesmo quando o outro nao consegue abrir conexao ate aqui.
fn pair_poll_loop(srv: Arc<Server>) {
    loop {
        std::thread::sleep(Duration::from_secs(3));
        let pend: Vec<(String, String)> = {
            let mut m = srv.lock();
            m.peers.pending_out.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(15 * 60));
            m.peers.pending_out.iter().map(|(k, (a, _))| (k.clone(), a.clone())).collect()
        };
        for (key, addr) in pend {
            let st = crate::peer::pair_status(&addr, &key);
            let mut m = srv.lock();
            if !m.peers.pending_out.contains_key(&key) { continue; }
            match st {
                Ok(crate::peer::PairState::Accepted(name, v)) => {
                    m.peers.pending_out.remove(&key);
                    let name = crate::peer::free_name(&m.cfg.peers, &name, &key);
                    let addrs = crate::peer::addrs_for(&addr, v["relay"].as_str());
                    if let Err(e) = crate::peer::save(&name, &addrs, &key) { proto::log(&format!("peers: guardar {name}: {e}")); continue; }
                    reload_cfg(&mut m);
                    proto::log(&format!("peers: {name} aceitou (consulta)"));
                    m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("{name} aceitou a conexão"), "body": format!("duck msg {name} \"...\" já funciona."), "color": "done"}));
                    srv.notify();
                }
                Ok(crate::peer::PairState::Denied) => {
                    m.peers.pending_out.remove(&key);
                    m.inbox.push(json!({"kind": "peer", "pane": 0, "title": "Pedido de conexão negado", "body": format!("{addr} negou o pedido (ou ele expirou)."), "color": "blocked"}));
                    srv.notify();
                }
                Ok(crate::peer::PairState::Waiting) | Err(_) => {}
            }
        }
    }
}

/// Agentes deste computador, para o outro escolher com quem falar.
fn sessions_out(m: &Mux) -> Value {
    let mut list: Vec<Value> = m.panes.iter().filter_map(|(&id, p)| {
        let a = p.agent.as_ref()?;
        let tab = locate(m, id).map(|(w, t)| m.workspaces[w].tabs[t].title.clone()).unwrap_or_default();
        let dir = p.cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string();
        Some(json!({"id": id, "tab": tab, "title": p.title, "dir": dir, "state": a.state, "agent": a.name}))
    }).collect();
    list.sort_by_key(|v| v["id"].as_u64());
    proto::ok(json!({"name": m.cfg.peer_name, "sessions": list}))
}

/// Pasta de downloads do usuario + Duck (Linux: xdg-user-dir).
fn downloads_dir() -> std::path::PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(std::path::PathBuf::from).unwrap_or_default();
    let xdg = (!cfg!(windows)).then(|| std::process::Command::new("xdg-user-dir").arg("DOWNLOAD").output().ok()).flatten()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|d| !d.is_empty() && d != home.to_string_lossy().as_ref());
    xdg.map(std::path::PathBuf::from).unwrap_or_else(|| home.join("Downloads")).join("Duck")
}

/// Nome de arquivo seguro (sem pasta, sem caracteres de controle).
fn safe_file_name(n: &str) -> String {
    let base = n.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = base.chars().filter(|c| !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|')).take(120).collect();
    let s = s.trim().trim_start_matches('.').to_string();
    if s.is_empty() { "arquivo".into() } else { s }
}

/// Caminho livre: nome.ext, nome (2).ext...
fn free_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    if !p.exists() { return p; }
    let (stem, ext) = match name.rsplit_once('.') { Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")), _ => (name.to_string(), String::new()) };
    (2..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

/// Arquivo de outro computador: fica guardado ate o usuario aprovar (ou vai
/// direto para Downloads/Duck com `peer.trust`).
fn file_in(srv: &Arc<Server>, v: &Value, who: &str) -> Result<Value, String> {
    use base64::Engine;
    let name = safe_file_name(v["name"].as_str().unwrap_or(""));
    let data = base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap_or("")).map_err(|e| format!("arquivo: {e}"))?;
    if data.len() > PEER_MAX_FILE { return Err(format!("arquivo grande demais (maximo {} MB)", PEER_MAX_FILE >> 20)); }
    let inbox_dir = proto::data_dir().join("incoming");
    std::fs::create_dir_all(&inbox_dir).map_err(|e| e.to_string())?;
    let tmp = inbox_dir.join(format!("{}-{name}", crate::secure::random_hex(4)));
    std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
    let size = human_size(data.len());
    let mut m = srv.lock();
    if m.cfg.peer_trust {
        let dst = accept_file(&tmp, &name)?;
        m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("Arquivo de {who}"), "body": format!("{name} ({size}) salvo em {}", dst.display()), "color": "done"}));
        srv.notify();
        return Ok(proto::ok(json!({"saved": true, "approval": false})));
    }
    let payload = json!({"tmp": tmp, "name": name, "from": who}).to_string();
    ask(&mut m, "file", 0, format!("{who} quer mandar o arquivo {name} ({size}). Aceitar salva em {}", downloads_dir().display()), payload);
    srv.notify();
    Ok(proto::ok(json!({"approval": true})))
}

fn accept_file(tmp: &std::path::Path, name: &str) -> Result<std::path::PathBuf, String> {
    let dir = downloads_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dst = free_path(&dir, name);
    if std::fs::rename(tmp, &dst).is_err() {
        std::fs::copy(tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        let _ = std::fs::remove_file(tmp);
    }
    Ok(dst)
}

fn human_size(n: usize) -> String {
    if n >= 1 << 20 { format!("{:.1} MB", n as f64 / (1u64 << 20) as f64) } else if n >= 1 << 10 { format!("{} KB", n >> 10) } else { format!("{n} B") }
}

/// Diagnostico: o outro pede para testarmos se ELE alcanca a gente de volta
/// e devolvemos o resultado de cada endereco (o IP de onde veio primeiro).
fn callback_in(v: &Value, ip: &str) -> Value {
    let mut addrs: Vec<String> = vec![];
    if !ip.is_empty() { addrs.push(join_ip(ip, v["port"].as_u64().unwrap_or(crate::peer::DEFAULT_PORT as u64))); }
    for a in v["addrs"].as_array().into_iter().flatten().filter_map(|a| a.as_str()) {
        if !addrs.iter().any(|x| x == a) && !a.starts_with("relay:") { addrs.push(a.to_string()); }
    }
    addrs.truncate(6);
    let hs: Vec<_> = addrs.into_iter().map(|a| std::thread::spawn(move || match crate::peer::ping(&a) {
        Ok(i) => json!({"addr": a, "ok": true, "ms": i.ms as u64}),
        Err(e) => json!({"addr": a, "ok": false, "error": e}),
    })).collect();
    proto::ok(json!({"results": hs.into_iter().filter_map(|h| h.join().ok()).collect::<Vec<_>>()}))
}

/// Mensagem que chegou de `from` (pareado): vai para o agente da conversa
/// (ou o do pane que o usuario esta olhando), com aprovacao, a menos que `peer.trust`.
fn peer_in(srv: &Arc<Server>, v: &Value, from: &str) -> Result<Value, String> {
    let mut m = srv.lock();
    let hops = v["hops"].as_u64().unwrap_or(1) as u32;
    if hops > m.cfg.peer_max_hops { return Err(format!("limite de {} idas e voltas", m.cfg.peer_max_hops)); }
    let from = from.to_string();
    let conv = clean(v["conv"].as_str().unwrap_or(""), 16);
    if conv.is_empty() { return Err("falta conv".into()); }
    if m.peers.closed.contains(&conv) { return Err(format!("a conversa {conv} foi encerrada pelo usuario de la")); }
    let text: String = v["text"].as_str().unwrap_or("").chars().take(PEER_MAX_TEXT).collect();
    if text.trim().is_empty() { return Err("falta text".into()); }
    let has_agent = |m: &Mux, id: Id| m.panes.get(&id).is_some_and(|p| p.agent.is_some());
    let local = m.convs.get(&conv).and_then(|c| c.local_pane);
    let want = clean(v["to_name"].as_str().unwrap_or(""), 80);
    let to = if !want.is_empty() {
        Some(pick_agent(&agent_names(&m), &want)?)
    } else {
        v["to"].as_u64().filter(|&id| has_agent(&m, id))
            .or(local.filter(|&id| has_agent(&m, id)))
            .or(front_pane(&m).filter(|&id| has_agent(&m, id)))
    };
    let preview = clean(&text.replace('\n', " "), 160);
    m.inbox.push(json!({"kind": "peer", "pane": to.unwrap_or(0), "title": format!("Mensagem de {from}"), "body": preview, "color": "working"}));
    srv.notify();
    let Some(to) = to else { return Err("nenhum agente para receber: o pane aberto la nao tem agente".into()) };
    let c = m.convs.entry(conv.clone()).or_default();
    c.peer = from.clone();
    c.hops = c.hops.max(hops);
    c.local_pane = Some(to);
    if let Some(r) = v["reply_pane"].as_u64() { c.remote_pane = Some(r); }
    let body = format!("[Duck · mensagem de {from} · conversa {conv}]\n{text}\n\n(Para responder: duck msg {from} --conv {conv} \"sua resposta\")");
    if m.cfg.peer_trust {
        if let Some(p) = m.panes.get_mut(&to) { queue_or_deliver(p, body); }
        Ok(proto::ok(json!({"pane": to, "approval": false})))
    } else {
        let title = m.panes.get(&to).map(|p| p.title.clone()).unwrap_or_default();
        ask(&mut m, "peer", to, format!("{from} quer mandar para o agente do pane {to} ({title}): {preview}"), body);
        Ok(proto::ok(json!({"pane": to, "approval": true})))
    }
}

/// Panes com agente e os nomes que servem para achar cada um (`duck msg --to`):
/// aba, titulo, pasta e sessao.
fn agent_names(m: &Mux) -> Vec<(Id, Vec<String>)> {
    let mut v: Vec<(Id, Vec<String>)> = m.panes.iter().filter(|(_, p)| p.agent.is_some()).map(|(&id, p)| {
        let tab = locate(m, id).map(|(w, t)| m.workspaces[w].tabs[t].title.clone()).unwrap_or_default();
        let dir = p.cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string();
        let sess = p.agent.as_ref().and_then(|a| a.session.clone()).unwrap_or_default();
        (id, [tab, p.title.clone(), dir, sess].into_iter().filter(|n| !n.is_empty()).collect())
    }).collect();
    v.sort_by_key(|x| x.0);
    v
}

/// Acha o agente pelo nome: id do pane, nome igual ou, se so um bater, parte do nome.
fn pick_agent(cands: &[(Id, Vec<String>)], want: &str) -> Result<Id, String> {
    if let Ok(id) = want.trim().trim_start_matches('#').parse::<Id>() { if cands.iter().any(|c| c.0 == id) { return Ok(id); } }
    let w = fold(want);
    if w.is_empty() { return Err("nome vazio".into()); }
    for exact in [true, false] {
        let hit: Vec<Id> = cands.iter().filter(|(_, ns)| ns.iter().any(|n| {
            let n = fold(n);
            if exact { n == w } else { n.contains(&w) }
        })).map(|c| c.0).collect();
        match hit.len() {
            0 => continue,
            1 => return Ok(hit[0]),
            _ => return Err(format!("mais de um agente com '{want}': {}. Use um nome mais exato ou o numero do pane. Dica: renomeie a aba (duplo clique) para um nome fixo, como \"monde\".", list_agents(cands, &hit))),
        }
    }
    let all: Vec<Id> = cands.iter().map(|c| c.0).collect();
    Err(format!("nenhum agente com '{want}'. Abertos: {}", if all.is_empty() { "nenhum".into() } else { list_agents(cands, &all) }))
}

/// Nome para comparar: minusculo, sem acento e sem os simbolos que o agente
/// poe no titulo (◐ ✳ ⠂...); espacos repetidos viram um.
fn fold(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        let c = match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a', 'é' | 'è' | 'ê' | 'ë' => 'e', 'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o', 'ú' | 'ù' | 'û' | 'ü' => 'u', 'ç' => 'c', 'ñ' => 'n',
            c => c,
        };
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '|' | '/') { out.push(c); }
        else if !out.is_empty() && !out.ends_with(' ') && (c.is_whitespace() || c.is_ascii_punctuation()) { out.push(' '); }
    }
    out.trim().to_string()
}

fn list_agents(cands: &[(Id, Vec<String>)], ids: &[Id]) -> String {
    cands.iter().filter(|c| ids.contains(&c.0)).map(|(id, ns)| format!("{id} ({})", ns.iter().take(2).cloned().collect::<Vec<_>>().join(" / "))).collect::<Vec<_>>().join(", ")
}

fn deliver(p: &mut Pane, text: &str) {
    p.delivered_at = Some(Instant::now());
    let bracketed = p.vt().term.mode().contains(TermMode::BRACKETED_PASTE);
    let clean_text: String = text.chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect();
    if bracketed { p.write(format!("\x1b[200~{}\x1b[201~", clean_text.replace('\n', "\r")).as_bytes()); }
    else { p.write(clean_text.replace('\n', " ").as_bytes()); }
    // O Enter vai depois: colado junto, o app trata como parte do texto.
    let io = p.io.clone();
    later(Duration::from_millis(350), move || { let _ = io.send(Io::Data(b"\r".to_vec())); });
}

fn scrub(m: &Mux, text: String) -> String {
    m.secrets.iter().fold(text, |t, re| re.replace_all(&t, "***").to_string())
}

// ------------------------------------------------------------------ eventos

#[derive(Default)]
struct Inbox { items: Vec<Value>, seq: u64, read: u64 }

/// Loop com verificador: o agente trabalha, para, o Duck roda a verificacao
/// (testes, build); falhou, a saida volta para o agente; passou ou acabaram
/// as voltas, o loop termina com aviso. Quem decide que acabou e o comando,
/// nao o agente.
#[derive(Clone, serde::Serialize)]
struct LoopRun {
    pane: Id,
    check: String,
    max: u32,
    /// Verificacoes feitas.
    iter: u32,
    /// "agent" (esperando o agente parar), "check" (rodando a verificacao),
    /// "passed", "failed", "stopped".
    phase: String,
    /// Quando o ultimo pedido foi entregue (o agente precisa parar depois disso).
    sent_at: u64,
    started: u64,
    last_exit: Option<i32>,
    last_out: String,
}

impl LoopRun {
    fn label(&self) -> String {
        match self.phase.as_str() {
            "passed" => format!("✓ {}/{}", self.iter, self.max),
            "failed" | "stopped" => format!("✗ {}/{}", self.iter, self.max),
            _ => format!("⟳ {}/{}", self.iter + 1, self.max),
        }
    }
    fn active(&self) -> bool { self.phase == "agent" || self.phase == "check" }
}

/// Roda a verificacao na pasta do pane (pwsh, ou bash dentro da distro do
/// WSL): exit code e o fim da saida, sem cores.
fn run_check(check: &str, cwd: &str, domain_cmd: &[String]) -> (i32, String) {
    let wsl = domain_cmd.first().is_some_and(|c| c.to_lowercase().contains("wsl"));
    let mut c = if wsl {
        let mut c = std::process::Command::new(&domain_cmd[0]);
        if let Some(i) = domain_cmd.iter().position(|a| a == "-d" || a == "--distribution") {
            if let Some(d) = domain_cmd.get(i + 1) { c.args(["-d", d]); }
        }
        c.args(["--cd", cwd, "--", "bash", "-lc", check]);
        c
    } else {
        // Windows: PowerShell. Linux/macOS: o shell padrao.
        let mut c = if cfg!(windows) {
            let mut c = std::process::Command::new("pwsh");
            c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", check]);
            c
        } else {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", check]);
            c
        };
        if std::path::Path::new(cwd).is_dir() { c.current_dir(cwd); }
        c
    };
    c.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
    for k in ["CLAUDECODE", "NO_COLOR"] { c.env_remove(k); }
    c.env("CI", "1");
    let out = match c.output() { Ok(o) => o, Err(e) => return (-1, format!("nao rodou: {e}")) };
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let ansi = regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07").unwrap();
    let text = ansi.replace_all(&text, "").replace('\r', "");
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(60)..].join("\n");
    (out.status.code().unwrap_or(-1), tail)
}

/// Fim de um loop: aviso na caixa de entrada e, sem janela, no canto da tela.
fn loop_finished(m: &mut Mux, l: &LoopRun) {
    let tab = m.workspaces.iter().flat_map(|w| w.tabs.iter()).find(|t| t.all().contains(&l.pane))
        .map(|t| if t.title.is_empty() { m.panes.get(&l.pane).map(|p| p.title.clone()).unwrap_or_default() } else { t.title.clone() }).unwrap_or_default();
    let (title, color) = match l.phase.as_str() {
        "passed" => (format!("Loop passou em {} volta(s)", l.iter), "done"),
        "stopped" => ("Loop parado".to_string(), "muted"),
        _ => (format!("Loop desistiu depois de {} volta(s)", l.iter), "blocked"),
    };
    let body = format!("{} · {}", l.check, tab.trim_start_matches(|c: char| !c.is_alphanumeric()));
    m.inbox.push(json!({"kind": "agent", "pane": l.pane, "title": title, "body": body, "color": color}));
    m.event_seq += 1;
    let ev = json!({"event": "loop", "pane": l.pane, "phase": l.phase, "iter": l.iter, "max": l.max, "check": l.check});
    m.events.push((m.event_seq, ev));
    if m.events.len() > 64 { m.events.remove(0); }
    // O aviso sai sempre pelo cartao do Duck no canto da tela.
    if l.phase != "stopped" {
        crate::gui::toast_card(&title, &body, &[("Abrir".into(), format!("duck://focus/{}", l.pane))], Some(color));
    }
}

/// Uma passada dos loops (thread dos agentes, a cada 2 s): agente parado
/// depois do ultimo pedido -> roda a verificacao numa thread.
fn loops_tick(srv: &Arc<Server>) {
    let mut m = srv.lock();
    if m.loops.is_empty() { return; }
    let ids: Vec<Id> = m.loops.keys().copied().collect();
    for id in ids {
        let Some(p) = m.panes.get(&id) else {
            let mut l = m.loops.remove(&id).unwrap();
            if l.active() { l.phase = "stopped".into(); loop_finished(&mut m, &l); }
            continue;
        };
        let l = &m.loops[&id];
        if l.phase != "agent" { continue; }
        // Parado de verdade: done/idle depois do pedido e sem saida ha 3 s.
        let stopped = p.agent.as_ref().is_some_and(|a| (a.state == "done" || a.state == "idle") && a.since >= l.sent_at)
            && p.last_output.elapsed() >= Duration::from_secs(3);
        if !stopped { continue; }
        let (check, cwd) = (l.check.clone(), p.cwd.clone());
        let domain_cmd = m.cfg.domains.iter().find(|d| d.name == p.domain).map(|d| d.cmd.clone()).unwrap_or_default();
        m.loops.get_mut(&id).unwrap().phase = "check".into();
        let srv = srv.clone();
        std::thread::spawn(move || {
            let (code, out) = run_check(&check, &cwd, &domain_cmd);
            let mut m = srv.lock();
            let shown = scrub(&m, out.clone());
            let Some(l) = m.loops.get_mut(&id) else { return };
            if l.phase != "check" { return; } // parado no meio
            l.iter += 1;
            l.last_exit = Some(code);
            l.last_out = out.clone();
            if code == 0 {
                l.phase = "passed".into();
            } else if l.iter >= l.max {
                l.phase = "failed".into();
            } else {
                l.phase = "agent".into();
                l.sent_at = now_secs();
                let msg = format!("[Loop do Duck, volta {}/{}] A verificação `{}` falhou (exit {code}). Corrija a causa e rode a verificação você mesmo antes de parar.\n\nFim da saída:\n{}",
                    l.iter + 1, l.max, l.check, shown);
                if let Some(p) = m.panes.get_mut(&id) {
                    queue_or_deliver(p, msg);
                }
            }
            let l = m.loops[&id].clone();
            if !l.active() { loop_finished(&mut m, &l); }
            drop(m);
            srv.notify();
        });
    }
    drop(m);
}

impl Inbox {
    /// Guarda um aviso (os 60 ultimos). `v` tem title, body, color e o que
    /// for preciso para agir depois (ext + item + actions, ou pane).
    fn push(&mut self, mut v: Value) {
        self.seq += 1;
        v["seq"] = json!(self.seq);
        v["at"] = json!(now_secs());
        self.items.push(v);
        if self.items.len() > 60 { self.items.remove(0); }
    }
    fn unread(&self) -> usize { self.items.iter().filter(|v| v["seq"].as_u64().unwrap_or(0) > self.read).count() }
}

fn emit(m: &mut Mux, event: &str, pane: Id) {
    let (title, cwd, state) = m.panes.get(&pane)
        .map(|p| (p.title.clone(), p.cwd.clone(), p.agent.as_ref().map(|a| a.state.clone()).unwrap_or_default()))
        .unwrap_or_default();
    m.event_seq += 1;
    let ev = json!({"event": event, "pane": pane, "title": title, "cwd": cwd, "state": state});
    if event == "attention" && (state == "blocked" || state == "done") {
        let tab = m.workspaces.iter().flat_map(|w| w.tabs.iter().map(move |t| (w, t))).find(|(_, t)| t.all().contains(&pane))
            .map(|(w, t)| format!("{} · {}", w.name, if t.title.is_empty() { "aba" } else { &t.title })).unwrap_or_default();
        let what = title.trim_start_matches(|c: char| !c.is_alphanumeric()).to_string();
        m.inbox.push(json!({
            "kind": "agent", "pane": pane, "state": state,
            "title": if state == "blocked" { "Agente precisa de você" } else { "Agente terminou" },
            "body": if what.is_empty() { tab.clone() } else { format!("{tab} · {what}") },
            "color": if state == "blocked" { "blocked" } else { "done" },
        }));
    }
    m.events.push((m.event_seq, ev));
    if m.events.len() > 64 { m.events.remove(0); }
    if let Some(cmd) = m.cfg.hooks.get(event).cloned() {
        run_hook(&cmd, event, pane, &title, &cwd, &state);
    }
}

fn run_hook(cmd: &str, event: &str, pane: Id, title: &str, cwd: &str, state: &str) {
    #[cfg(windows)]
    let mut c = {
        // raw_arg: o Command escaparia as aspas com \" e o cmd nao entende.
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd.exe");
        c.arg("/C").raw_arg(cmd);
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    c.env("DUCK_EVENT", event).env("DUCK_PANE", pane.to_string()).env("DUCK_TITLE", title)
        .env("DUCK_CWD", cwd).env("DUCK_STATE", state)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let _ = c.spawn();
}

/// Pane visivel numa janela focada: atencao nele nao faz sentido.
fn is_seen(m: &Mux, id: Id) -> bool {
    m.clients.values().filter(|c| c.focused).any(|c| {
        m.workspaces.iter().find(|w| w.name == c.workspace)
            .and_then(|w| w.tabs.get(w.active))
            .is_some_and(|t| t.active == id)
    })
}

/// Pane visto: a atencao sai e o "terminou" vira "parado" (done = terminou e
/// ninguem viu ainda, como no herdr). true = algum estado mudou.
fn clear_seen(m: &mut Mux) -> bool {
    let ids: Vec<Id> = m.panes.keys().copied().collect();
    let mut changed = false;
    for id in ids {
        if !is_seen(m, id) { continue; }
        let Some(p) = m.panes.get_mut(&id) else { continue };
        p.attention = false;
        if p.agent.as_mut().is_some_and(mark_seen) { changed = true; emit(m, "agent-state-changed", id); }
    }
    changed
}

/// done visto vira idle. true = mudou.
fn mark_seen(a: &mut Agent) -> bool {
    if a.state != "done" { return false; }
    a.state = "idle".into();
    a.since = now_secs();
    true
}

fn set_state(m: &mut Mux, id: Id, state: &str, name: Option<&str>, source: &str) {
    let seen = is_seen(m, id);
    let Some(p) = m.panes.get_mut(&id) else { return };
    if state == "none" {
        if let Some(a) = p.agent.as_mut() {
            if a.state == "working" { a.work_secs += now_secs().saturating_sub(a.since); }
            a.turn_end = a.work_secs > 0;
        }
        flush_turn(m, id);
        if let Some(p) = m.panes.get_mut(&id) { p.agent = None; }
        return;
    }
    let a = p.agent.get_or_insert_with(|| Agent { name: name.unwrap_or("agent").into(), ..Default::default() });
    if let Some(n) = name { a.name = n.into(); }
    // Hook e OSC 7501 vem do proprio agente: a heuristica espera.
    if source == "hook" || source == "osc" { a.hook_at = Some(Instant::now()); a.event_at = Some(now_secs()); }
    if source == "osc" { a.event = Some("osc".into()); }
    a.source = source.into();
    if a.state == state { return; }
    // Tempo trabalhando: soma cada trecho em working; o turno fecha em done/idle.
    if a.state == "working" { a.work_secs += now_secs().saturating_sub(a.since); }
    if matches!(state, "done" | "idle") && a.work_secs > 0 { a.turn_end = true; }
    a.state = state.into();
    a.since = now_secs();
    a.msg = None;
    if state == "done" { a.done_at = Some(a.since); }
    // Atencao so na passagem para blocked/done (nao a cada troca enquanto ela
    // continua marcada, senao cada working->done de novo avisava outra vez).
    let call = (state == "blocked" || state == "done") && !seen;
    if call { p.attention = true; }
    // Recado na fila: entregue quando o agente para (sem interromper o trabalho).
    if !p.queue.is_empty() && p.ready_for_msg() {
        let text = p.queue.remove(0);
        deliver(p, &text);
        p.attention = false;
    }
    emit(m, "agent-state-changed", id);
    if call { emit(m, "attention", id); }
    // Pelo hook os tokens chegam depois deste set_state: o set-state grava.
    if source != "hook" { flush_turn(m, id); }
}

/// Grava o turno que acabou (crate::report). Repaint de 1-2s da heuristica
/// nao vira turno: fica somando ate passar de 3s.
fn flush_turn(m: &mut Mux, id: Id) {
    let Some(p) = m.panes.get_mut(&id) else { return };
    let cwd = p.cwd.clone();
    let Some(a) = p.agent.as_mut().filter(|a| a.turn_end) else { return };
    a.turn_end = false;
    if a.work_secs < 3 { return; }
    let mut rec = json!({"at": now_secs(), "agent": a.name, "cwd": cwd, "secs": a.work_secs, "source": a.source});
    if let Some(s) = &a.session { rec["session"] = json!(s); }
    if let Some(t) = a.session_tokens { rec["tokens"] = json!(t); }
    a.work_secs = 0;
    #[cfg(test)]
    TURNS.lock().unwrap().push((id, rec));
    #[cfg(not(test))]
    crate::report::log_turn(&rec);
}

#[cfg(test)]
static TURNS: Mutex<Vec<(Id, Value)>> = Mutex::new(Vec::new());

fn ask(m: &mut Mux, kind: &str, pane: Id, text: String, payload: String) -> u64 {
    m.approval_seq += 1;
    let id = m.approval_seq;
    m.approvals.push(Approval { id, kind: kind.into(), text, pane, payload, decided: None });
    emit(m, "approval", pane);
    if let Some(e) = m.events.last_mut() { e.1["approval"] = json!(id); }
    id
}

fn event_loop(srv: Arc<Server>, rx: std::sync::mpsc::Receiver<(Id, TE)>) {
    while let Ok((id, ev)) = rx.recv() {
        let mut m = srv.lock();
        let theme = m.theme().clone();
        let clip_mode = m.cfg.clipboard_write.clone();
        let seen = is_seen(&m, id);
        let Some(p) = m.panes.get_mut(&id) else { continue };
        let muted = Instant::now() < p.mute_replies_until;
        match ev {
            // DA1: anuncia sixel (4), como o foot e o xterm com sixel; sem isso
            // chafa/img2sixel/lsix nao mandam imagem. O resto vai como veio.
            TE::PtyWrite(s) => if !muted { p.write(if s == "\x1b[?6c" { b"\x1b[?62;4;22c" } else { s.as_bytes() }) },
            TE::Title(t) => p.title = clean(&t, 200),
            TE::ResetTitle => p.title.clear(),
            TE::Bell => {
                if muted { continue; }
                p.bell_at = Some(Instant::now());
                if !seen { p.attention = true; }
                emit(&mut m, "bell", id);
            }
            TE::ClipboardStore(_, text) => {
                if muted { continue; }
                // OSC 52: um app (ou um arquivo exibido com cat) escrevendo no
                // seu clipboard e o ataque "o proximo Ctrl+V roda o meu comando".
                match clip_mode.as_str() {
                    "allow" => { m.clipboard.0 += 1; m.clipboard.1 = text; }
                    "deny" => proto::log(&format!("OSC 52 negado no pane {id}")),
                    _ => {
                        let preview: String = clean(&text.replace('\n', "⏎"), 160);
                        let title = p.title.clone();
                        ask(&mut m, "clipboard", id, format!("O pane {id} ({title}) quer copiar para o clipboard: {preview}"), text);
                    }
                }
            }
            TE::ColorRequest(i, f) => {
                let c = match i {
                    256 => theme.fg,
                    257 => theme.bg,
                    258 => theme.cursor,
                    i if i < 16 => theme.palette[i],
                    i if i < 256 => theme.resolve(idx256(i as u8)),
                    _ => theme.fg,
                };
                if !muted { p.write(f(ARgb { r: c.0, g: c.1, b: c.2 }).as_bytes()); }
            }
            TE::TextAreaSizeRequest(f) => {
                let (cw, ch) = p.vt().gfx.cell;
                if !muted { p.write(f(WindowSize { num_lines: p.rows, num_cols: p.cols, cell_width: cw.round() as u16, cell_height: ch.round() as u16 }).as_bytes()); }
            }
            _ => continue,
        }
        drop(m);
        srv.notify();
    }
}

/// Solta o synchronized output de quem nao mandou o fim do quadro a tempo.
fn sync_loop(srv: Arc<Server>) {
    loop {
        {
            let (lock, cv) = &srv.sync;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match *g {
                    None => g = cv.wait(g).unwrap_or_else(|e| e.into_inner()),
                    Some(d) if d > Instant::now() => g = cv.wait_timeout(g, d - Instant::now()).unwrap_or_else(|e| e.into_inner()).0,
                    Some(_) => { *g = None; break; }
                }
            }
        }
        let mut m = srv.lock();
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        for p in m.panes.values_mut() {
            let mut g = p.vt();
            let st = g.parser.sync_timeout().sync_timeout();
            match st {
                Some(d) if d <= now => { let v = &mut *g; v.parser.stop_sync(&mut v.term) }
                Some(d) => next = Some(next.map_or(d, |n| n.min(d))),
                None => {}
            }
        }
        drop(m);
        if let Some(n) = next { *srv.sync.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(n); }
        srv.notify();
    }
}

// ------------------------------------------------------------------ agentes

/// Depois de entregar um recado, quanto esperar antes do proximo.
const MSG_SETTLE: Duration = Duration::from_secs(4);
/// Sem saida ha esse tempo e com cara de parado: a fila anda mesmo que o
/// estado diga outra coisa (Esc no meio do trabalho nao dispara o Stop).
const MSG_QUIET: Duration = Duration::from_secs(5);

const BLOCKED_HINTS: [&str; 6] = ["Do you want to", "Would you like to", "❯ 1. Yes", "(y/n)", "[Y/n]", "Allow "];

fn agent_loop(srv: Arc<Server>) {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let Ok(mut sys) = System::new() else { return };
    let mut children: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    let mut tick = 0u64;
    let mut last_scan: Option<Instant> = None;
    let mut last_ids: Vec<Id> = Vec::new();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        // Arvore de processos a cada 6s (a varredura custa ~20ms); titulo e
        // estado a cada 2s. Um agente so aparece ou some com saida no pane
        // (o comando digitado, o prompt de volta), entao sem saida nova e sem
        // pane novo a varredura e pulada; uma a cada minuto pega o resto.
        let scan = tick % 3 == 0 && {
            let m = srv.lock();
            let mut ids: Vec<Id> = m.panes.keys().copied().collect();
            ids.sort_unstable();
            let due = !ids.is_empty() && match last_scan {
                None => true,
                Some(t) => ids != last_ids || t.elapsed() >= Duration::from_secs(60)
                    || m.panes.values().any(|p| p.last_output > t),
            };
            last_ids = ids;
            due
        };
        if scan {
            last_scan = Some(Instant::now());
            sys.refresh_processes_specifics(ProcessesToUpdate::All, true,
                ProcessRefreshKind::nothing().with_exe(UpdateKind::Never));
            children.clear();
            for (pid, pr) in sys.processes() {
                if let Some(pp) = pr.parent() {
                    let name = pr.name().to_string_lossy().to_lowercase();
                    children.entry(pp.as_u32()).or_default().push((pid.as_u32(), name));
                }
            }
        }
        tick += 1;
        let mut m = srv.lock();
        let agents = m.cfg.agents.clone();
        let ids: Vec<Id> = m.panes.keys().copied().collect();
        let mut changed = false;
        for id in ids {
            let p = &m.panes[&id];
            let mut found: Option<String> = None;
            if let Some(root) = p.pid {
                let mut stack = vec![root];
                'outer: while let Some(cur) = stack.pop() {
                    for (cpid, name) in children.get(&cur).into_iter().flatten() {
                        let base = name.trim_end_matches(".exe");
                        if let Some(a) = agents.iter().find(|a| base == a.as_str() || base.starts_with(&format!("{a}-"))) {
                            found = Some(a.clone());
                            break 'outer;
                        }
                        stack.push(*cpid);
                    }
                }
            }
            // Titulo (o WSL nao expoe o processo): o Claude Code poe "✳" ou
            // um spinner braille no titulo.
            let spinner = p.title.chars().next().is_some_and(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
            if found.is_none() && (p.title.starts_with('✳') || spinner) { found = Some("claude".into()); }
            if found.is_none() {
                let tl = p.title.to_lowercase();
                found = agents.iter().find(|a| tl.contains(a.as_str())).cloned();
            }
            let hook_fresh = p.agent.as_ref().and_then(|a| a.hook_at).is_some_and(|t| t.elapsed() < Duration::from_secs(600));
            if found.is_none() {
                if p.agent.as_ref().is_some_and(|a| a.source == "auto") {
                    m.panes.get_mut(&id).unwrap().agent = None;
                    changed = true;
                }
                continue;
            }
            if hook_fresh { continue; }
            let hint = screen_hint(m.panes.get_mut(&id).unwrap());
            let p = &m.panes[&id];
            // Claude Code: o titulo diz o estado (spinner = trabalhando, ✳ = parado).
            // A saida nao serve: parado, ele ainda redesenha a linha de status.
            let idle_title = p.title.starts_with('✳');
            let was_working = p.agent.as_ref().filter(|a| a.state == "working");
            // So "terminou" (com aviso) se trabalhou de verdade, nao por um repaint.
            let long_work = was_working.is_some_and(|a| now_secs().saturating_sub(a.since) >= 8);
            let state = if hint.is_some() {
                "blocked"
            } else if spinner || (!idle_title && p.last_output.elapsed() < Duration::from_millis(1500)) {
                "working"
            } else if was_working.is_some() {
                if long_work { "done" } else { "idle" }
            } else {
                p.agent.as_ref().map(|a| a.state.as_str()).filter(|s| !s.is_empty()).unwrap_or("idle")
            }.to_string();
            let before = p.agent.as_ref().map(|a| a.state.clone());
            set_state(&mut m, id, &state, found.as_deref(), "auto");
            if before.as_deref() != Some(state.as_str()) { changed = true; }
        }
        if drain_queues(&mut m) { changed = true; }
        drop(m);
        if changed { srv.notify(); }
        loops_tick(&srv);
    }
}

/// Recados presos: o estado so muda pelos hooks, e eles falham (Esc
/// interrompe sem Stop; um hook que nao rodou). Se a fila tem recado e o
/// agente esta visivelmente parado (titulo ✳ do Claude, tela quieta, nada
/// pedindo resposta), entrega o proximo. true = entregou algum.
fn drain_queues(m: &mut Mux) -> bool {
    let mut any = false;
    for p in m.panes.values_mut() {
        if p.queue.is_empty() || p.agent.is_none() { continue; }
        let settled = p.delivered_at.is_none_or(|t| t.elapsed() >= MSG_SETTLE);
        let parked = p.ready_for_msg() || (settled && looks_parked(p));
        if !parked { continue; }
        let text = p.queue.remove(0);
        deliver(p, &text);
        p.attention = false;
        any = true;
    }
    any
}

/// Parado pela tela, sem confiar no estado: titulo ✳ (sem spinner), sem
/// saida ha alguns segundos e nenhuma pergunta na tela.
fn looks_parked(p: &mut Pane) -> bool {
    if !p.title.starts_with('✳') || p.last_output.elapsed() < MSG_QUIET { return false; }
    screen_hint(p).is_none()
}

/// As 12 ultimas linhas da tela (onde aparecem as perguntas do agente).
fn screen_tail(t: &Term<Listener>) -> String {
    let rows = t.screen_lines() as i32;
    (rows.saturating_sub(12)..rows).map(|l| line_text(t, l)).collect::<Vec<_>>().join("\n")
}

/// Pergunta na tela do agente; so rele a tela se ela mudou desde a ultima vez.
fn screen_hint(p: &mut Pane) -> Option<&'static str> {
    let vt = p.vt();
    if let Some((gen, hint)) = p.tail { if gen == vt.gen { return hint; } }
    let hint = blocked_hint(&screen_tail(&vt.term));
    let gen = vt.gen;
    drop(vt);
    p.tail = Some((gen, hint));
    hint
}

fn blocked_hint(screen: &str) -> Option<&'static str> { BLOCKED_HINTS.iter().copied().find(|h| screen.contains(h)) }

/// O que o glifo do titulo diz (Claude Code: spinner braille trabalhando, ✳ parado).
fn title_glyph(title: &str) -> (String, &'static str) {
    let c = title.chars().next();
    let g = c.map(String::from).unwrap_or_default();
    match c {
        Some(c) if ('\u{2800}'..='\u{28ff}').contains(&c) => (g, "spinner: trabalhando"),
        Some('✳') => (g, "✳: parado"),
        _ => (g, "sem glifo de agente"),
    }
}

/// `duck why`: de onde vem o estado do agente do pane, com os sinais que a
/// heuristica olha. `lines` e o mesmo em texto, para a CLI e o painel.
fn why(p: &Pane, id: Id) -> Value {
    let now = now_secs();
    let ago = |s: u64| fmt_ago(now.saturating_sub(s));
    let a = p.agent.as_ref();
    let hint = blocked_hint(&screen_tail(&p.vt().term));
    let (glyph, glyph_says) = title_glyph(&p.title);
    let hook_age = a.and_then(|a| a.hook_at).map(|t| t.elapsed().as_secs());
    let hook_fresh = hook_age.is_some_and(|s| s < 600);
    let out_age = p.last_output.elapsed().as_secs();
    let delivered = p.delivered_at.map(|t| t.elapsed().as_secs());
    let mut lines = Vec::new();
    match a {
        None => lines.push("sem agente neste pane".to_string()),
        Some(a) => {
            lines.push(format!("{} {} ha {} (fonte: {})", a.name, a.state, ago(a.since), if a.source.is_empty() { "?" } else { &a.source }));
            match (&a.event, a.event_at) {
                (Some(e), Some(t)) => lines.push(format!("ultimo evento: {e} ha {}", ago(t))),
                _ => lines.push("nenhum evento de hook/OSC (estado pela heuristica)".into()),
            }
            if hook_fresh { lines.push("hook/OSC recente (< 10 min): a heuristica nao mexe no estado".into()); }
            else if a.source != "auto" { lines.push("hook/OSC antigo (> 10 min): a heuristica volta a valer".into()); }
            if let Some(m) = &a.msg { lines.push(format!("texto: {m}")); }
        }
    }
    lines.push(format!("titulo: {} ({glyph_says})", if glyph.is_empty() { "vazio".into() } else { glyph.clone() }));
    lines.push(format!("ultima saida ha {}", fmt_ago(out_age)));
    lines.push(match hint { Some(h) => format!("tela tem pergunta: \"{h}\""), None => "tela sem pergunta (BLOCKED_HINTS)".into() });
    lines.push(format!("fila: {} recado(s){}", p.queue.len(), if p.ready_for_msg() { ", pronto para receber" } else { "" }));
    if let Some(d) = delivered { lines.push(format!("ultimo recado entregue ha {}", fmt_ago(d))); }
    json!({
        "pane": id, "state": a.map(|a| a.state.clone()), "source": a.map(|a| a.source.clone()),
        "since_secs": a.map(|a| now.saturating_sub(a.since)), "event": a.and_then(|a| a.event.clone()),
        "event_secs": a.and_then(|a| a.event_at).map(|t| now.saturating_sub(t)), "hook_fresh": hook_fresh,
        "title": p.title, "title_glyph": glyph, "title_says": glyph_says, "last_output_secs": out_age,
        "blocked_hint": hint, "queue": p.queue.len(), "delivered_secs": delivered, "ready": p.ready_for_msg(),
        "lines": lines,
    })
}

fn fmt_ago(s: u64) -> String {
    if s < 60 { format!("{s}s") } else if s < 3600 { format!("{}min", s / 60) } else if s < 86400 { format!("{}h", s / 3600) } else { format!("{}d", s / 86400) }
}

/// Fila de recados: rm (cancela), up (sobe um), now (tira para entregar ja).
/// Devolve o recado tirado (rm/now).
fn queue_op(q: &mut Vec<String>, op: &str, i: usize) -> Result<Option<String>, String> {
    if i >= q.len() { return Err(format!("recado {} nao existe (fila com {})", i + 1, q.len())); }
    match op {
        "rm" | "now" => Ok(Some(q.remove(i))),
        "up" => { if i > 0 { q.swap(i, i - 1); } Ok(None) }
        _ => Err(format!("operacao de fila desconhecida: {op}")),
    }
}

// ------------------------------------------------------------------ frames

fn ensure_workspace(m: &mut Mux, srv: &Arc<Server>, name: &str) -> Result<(), String> {
    if m.workspaces.iter().any(|w| w.name == name) { return Ok(()); }
    let id = spawn_pane(srv, m, SpawnOpts::shell())?;
    m.workspaces.push(Workspace { name: name.into(), tabs: vec![Tab::new(id, "")], active: 0 });
    Ok(())
}

fn client_ws(m: &mut Mux, srv: &Arc<Server>, client: &str) -> Result<usize, String> {
    let name = m.clients.get(client).map(|c| c.workspace.clone())
        .filter(|n| m.workspaces.iter().any(|w| &w.name == n) || m.workspaces.is_empty())
        .or_else(|| m.workspaces.first().map(|w| w.name.clone()))
        .unwrap_or_else(|| "default".into());
    ensure_workspace(m, srv, &name)?;
    view(m, client, &name);
    Ok(m.workspaces.iter().position(|w| w.name == name).unwrap())
}

/// Aponta a janela do cliente para o workspace.
fn view(m: &mut Mux, client: &str, ws: &str) {
    m.clients.entry(client.into()).or_insert(ClientView { workspace: ws.into(), focused: true }).workspace = ws.into();
}

/// O estado que mais pede voce: blocked > done (nao visto) > working > idle.
fn worst_state(a: String, b: String) -> String {
    let rank = |s: &str| match s { "blocked" => 4, "done" => 3, "working" => 2, "idle" => 1, _ => 0 };
    if rank(&b) > rank(&a) { b } else { a }
}

fn tab_state(m: &Mux, t: &Tab) -> (String, bool) {
    let mut best = String::new();
    let mut att = false;
    for id in t.all() {
        if let Some(p) = m.panes.get(&id) {
            att |= p.attention;
            if let Some(a) = &p.agent { best = worst_state(best, a.state.clone()); }
        }
    }
    (best, att)
}

/// Trecho de uma linha: coluna, texto, fg, bg, flags, link OSC 8.
#[derive(Debug, Clone, PartialEq)]
struct Run(usize, String, i64, i64, u16, Option<String>);

/// Linha pronta para o fio: hash das celulas (o que o cliente ja tem) e os
/// runs ja em JSON (`[[col,"texto",fg,bg,flags],...]`).
#[derive(Clone)]
struct Row { hash: u64, json: Arc<str> }

/// Linhas montadas da ultima vez e com que estado do terminal: (gen do Vt,
/// largura, altura, mascara de segredos). Mesma chave = mesma tela.
#[derive(Default)]
struct RowCache { key: Option<(u64, u16, u16, bool)>, rows: Arc<Vec<Row>> }

/// Hash das celulas da linha, direto da grade (sem montar texto). Passo
/// bijetivo por palavra: linhas que diferem numa celula nunca colidem.
fn row_hash(row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>, cols: usize, masked: bool) -> u64 {
    let mut h: u64 = 0x243F_6A88_85A3_08D3 ^ cols as u64 ^ ((masked as u64) << 63);
    let mut mix = |v: u64| h = (h.rotate_left(5) ^ v).wrapping_mul(0x517C_C1B7_2722_0A95);
    for c in 0..cols {
        let cell = &row[Column(c)];
        mix(cell.c as u64 | (cell.flags.bits() as u64) << 32);
        mix(enc(cell.fg) as u64);
        mix(enc(cell.bg) as u64);
        if let Some(z) = cell.zerowidth() { for ch in z { mix(*ch as u64 | 1 << 40); } }
        if let Some(l) = cell.hyperlink() {
            for b in l.uri().bytes().chain([0]).chain(l.id().bytes()) { mix(b as u64 | 1 << 41); }
        }
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

/// Runs da linha: celulas vizinhas com o mesmo estilo viram um trecho;
/// espaco sem fundo nem sublinhado nao vai.
fn row_runs(row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>, cols: usize) -> Vec<Run> {
    let mut out = Vec::new();
    // (run, chars no texto)
    let mut run: Option<(Run, usize)> = None;
    let flush = |run: &mut Option<(Run, usize)>, out: &mut Vec<Run>| {
        if let Some((r, _)) = run.take() {
            if !(r.1.trim().is_empty() && r.3 == BG && r.4 & 4 == 0) { out.push(r); }
        }
    };
    for col in 0..cols {
        let cell = &row[Column(col)];
        let f = cell.flags;
        if f.contains(Flags::WIDE_CHAR_SPACER) || f.contains(Flags::LEADING_WIDE_CHAR_SPACER) { continue; }
        let (mut fg, mut bg) = (enc(cell.fg), enc(cell.bg));
        if f.contains(Flags::INVERSE) { std::mem::swap(&mut fg, &mut bg); }
        if f.contains(Flags::HIDDEN) { fg = bg; }
        let mut fl = 0u16;
        if f.contains(Flags::BOLD) { fl |= 1; }
        if f.contains(Flags::ITALIC) { fl |= 2; }
        if f.intersects(Flags::ALL_UNDERLINES) { fl |= 4; }
        if f.contains(Flags::STRIKEOUT) { fl |= 8; }
        if f.contains(Flags::DIM) { fl |= 16; }
        if f.contains(Flags::WIDE_CHAR) { fl |= 32; }
        // OSC 8: link que o app pos no texto (o destino pode diferir do texto).
        let link = cell.hyperlink().map(|h| clean(h.uri(), 2048)).filter(|u| !crate::gfx::is_marker(u));
        let same = run.as_ref().is_some_and(|(r, n)| r.2 == fg && r.3 == bg && r.4 == fl && fl & 32 == 0 && r.5 == link && r.0 + n == col);
        if !same { flush(&mut run, &mut out); run = Some((Run(col, String::new(), fg, bg, fl, link), 0)); }
        let (r, n) = run.as_mut().unwrap();
        // O alacritty guarda o \t na celula onde o tab comecou (para copiar),
        // e as celulas ate a parada ja vem em branco: desenhado como tab, o
        // shaper o alargaria e empurraria o resto da linha para fora do pane.
        r.1.push(if cell.c == '\t' { ' ' } else { cell.c });
        *n += 1;
        if let Some(z) = cell.zerowidth() { r.1.extend(z.iter()); *n += z.len(); }
    }
    flush(&mut run, &mut out);
    out
}

fn runs_json(runs: &[Run]) -> Arc<str> {
    let mut b: Vec<u8> = Vec::with_capacity(runs.iter().map(|r| r.1.len() + 24).sum::<usize>() + 2);
    b.push(b'[');
    for (i, r) in runs.iter().enumerate() {
        if i > 0 { b.push(b','); }
        let _ = write!(b, "[{},", r.0);
        let _ = serde_json::to_writer(&mut b, &r.1);
        let _ = write!(b, ",{},{},{}", r.2, r.3, r.4);
        if let Some(u) = &r.5 { b.push(b','); let _ = serde_json::to_writer(&mut b, u); }
        b.push(b']');
    }
    b.push(b']');
    String::from_utf8(b).unwrap_or_default().into()
}

/// Linhas visiveis do pane: as que nao mudaram (mesmo hash) saem do cache sem
/// montar nada; mudou o Vt, recalcula so os hashes.
fn pane_rows(p: &mut Pane, h: u16, masked: bool) -> Arc<Vec<Row>> {
    let vt = p.vt.clone();
    let vt = lock_vt(&vt);
    let t = &vt.term;
    let cols = t.columns();
    let key = (vt.gen, cols as u16, h, masked);
    if p.cache.key == Some(key) { return p.cache.rows.clone(); }
    let old: HashMap<u64, &Row> = p.cache.rows.iter().map(|r| (r.hash, r)).collect();
    let offset = t.grid().display_offset() as i32;
    let screen = t.screen_lines();
    let re = config::screen_secrets();
    let mut rows = Vec::with_capacity(h as usize);
    let mut found = Vec::new();
    for i in 0..h as usize {
        if i >= screen { rows.push(Row { hash: 0, json: "[]".into() }); continue; }
        let row = &t.grid()[Line(i as i32 - offset)];
        let hash = row_hash(row, cols, masked);
        if let Some(r) = old.get(&hash) { rows.push((*r).clone()); continue; }
        let mut runs = row_runs(row, cols);
        // Tokens na tela viram bolinhas (o app continua vendo o texto real).
        if masked { found.extend(mask_row(&mut runs, re)); }
        rows.push(Row { hash, json: runs_json(&runs) });
    }
    drop(old);
    drop(vt);
    for tok in found {
        use std::hash::{Hash, Hasher};
        let mut hs = std::collections::hash_map::DefaultHasher::new();
        tok.hash(&mut hs);
        if p.secrets_seen.insert(hs.finish()) && p.secrets_seen.len() < 500 { p.secrets_new.push(tok.chars().take(4).collect()); }
    }
    let rows = Arc::new(rows);
    p.cache = RowCache { key: Some(key), rows: rows.clone() };
    rows
}

/// Troca por bolinhas os caracteres de token numa linha (runs da tela) e
/// devolve o texto dos tokens achados.
fn mask_row(runs: &mut [Run], re: &regex::Regex) -> Vec<String> {
    // Texto da linha com a coluna de cada char.
    let mut text = String::new();
    let mut cols: Vec<usize> = Vec::new();
    let mut last_end = 0usize;
    for r in runs.iter() {
        let step = if r.4 & 32 != 0 { 2 } else { 1 };
        let col = r.0;
        // Buraco entre runs (espacos que nao vieram): vira espaco.
        for gap in last_end..col { text.push(' '); cols.push(gap); }
        for (i, ch) in r.1.chars().enumerate() { text.push(ch); cols.push(col + i * step); }
        last_end = col + r.1.chars().count() * step;
    }
    let mut hidden = std::collections::HashSet::new();
    let mut found = Vec::new();
    for m in re.find_iter(&text) {
        let a = text[..m.start()].chars().count();
        let n = m.as_str().chars().count();
        for c in &cols[a..a + n] { hidden.insert(*c); }
        found.push(m.as_str().to_string());
    }
    if hidden.is_empty() { return found; }
    for r in runs.iter_mut() {
        let step = if r.4 & 32 != 0 { 2 } else { 1 };
        let col = r.0;
        r.1 = r.1.chars().enumerate().map(|(i, ch)| if hidden.contains(&(col + i * step)) { '•' } else { ch }).collect();
    }
    found
}

/// Pane no frame: metadados (JSON) e as linhas visiveis (compartilhadas
/// entre os clientes; cada um manda so o que ainda nao tem).
struct PaneOut { id: Id, w: u16, h: u16, meta: Value, rows: Arc<Vec<Row>> }

/// Frame montado com o lock; o `encode` de cada cliente roda fora dele.
struct FrameOut { head: Value, panes: Vec<PaneOut> }

fn pane_json(p: &mut Pane, id: Id, r: Rect, floating: bool, cap: (usize, f64, bool)) -> PaneOut {
    p.resolve_marks();
    if p.cols != r.w || p.rows != r.h {
        // Pane recuperado de um server anterior (cols = 0): o pty ja tem este
        // tamanho, e o mesmo tamanho nao avisa ninguem. Uma linha a menos e
        // de volta manda o SIGWINCH (no Windows, o ConPTY repinta a tela).
        let cell = { let c = p.vt().gfx.cell; (c.0.round() as u16, c.1.round() as u16) };
        if p.cols == 0 { let _ = p.io.send(Io::Resize(r.w, r.h.saturating_sub(1).max(1), cell.0, cell.1)); }
        p.cols = r.w;
        p.rows = r.h;
        let lines = p.history_lines(cap.0, cap.1);
        {
            let mut vt = p.vt();
            vt.term.resize(Dims { cols: r.w as usize, lines: r.h as usize });
            vt.term.set_options(TermConfig { scrolling_history: lines, osc52: Osc52::OnlyCopy, ..TermConfig::default() });
        }
        let _ = p.io.send(Io::Resize(r.w, r.h, cell.0, cell.1));
        if !p.marks.is_empty() { p.reanchor = true; p.marks_pending = true; p.last_output = Instant::now(); }
    }
    let masked = cap.2 && p.reveal_until.is_none_or(|t| t < Instant::now());
    let rows = pane_rows(p, r.h, masked);
    let (history, offset, mode, cursor) = {
        let vt = p.vt();
        let content = vt.term.renderable_content();
        (vt.term.history_size() as i64, content.display_offset as i32, content.mode, content.cursor)
    };
    let images = pane_images(p, r.h);
    let show_cursor = mode.contains(TermMode::SHOW_CURSOR) && offset == 0 && cursor.shape != CursorShape::Hidden;
    let cur = if show_cursor {
        let shape = match cursor.shape { CursorShape::Beam => "beam", CursorShape::Underline => "underline", _ => "block" };
        json!([cursor.point.column.0, cursor.point.line.0 + offset, shape])
    } else { Value::Null };
    // Sticky scroll: o comando cuja saida esta no topo da tela.
    let top = history - offset as i64;
    let sticky = if offset > 0 {
        p.marks.iter().rev().find(|k| k.prompt < top && k.out_end.is_none_or(|e| e > top)).map(|k| k.command.clone()).filter(|c| !c.is_empty())
    } else { None };
    // Onde comeca o que o usuario esta digitando agora (sugestao inline).
    let input = p.marks.last().filter(|k| k.out_start.is_none() && offset == 0)
        .and_then(|k| k.input).map(|(abs, col)| json!([abs - history, col]));
    // Blocos de comando visiveis (linha da tela) e todos (fracao, p/ a barra).
    let total = (history + r.h as i64).max(1);
    let mut blocks = Vec::new();
    let mut ticks = Vec::new();
    let rel = |a: i64| a - history + offset as i64;
    // O ultimo bloco que comecou acima da tela tambem vai (o cartao dele continua aqui).
    let above = p.marks.iter().rposition(|k| rel(k.prompt) < 0 && k.prompt > i64::MIN / 2);
    for (i, k) in p.marks.iter().enumerate() {
        let row = rel(k.prompt);
        if (row >= 0 && row < r.h as i64) || Some(i) == above {
            blocks.push(json!({"row": row, "exit": k.exit, "ms": k.dur_ms, "cmd": k.command, "abs": k.prompt,
                "out": k.out_start.map(rel), "end": k.out_end.map(rel),
                "n": match (k.out_start, k.out_end) { (Some(a), Some(b)) => b - a, _ => 0 }}));
        }
        if k.prompt > i64::MIN / 2 {
            ticks.push(json!([k.prompt as f64 / total as f64, match k.exit { None => 0, Some(0) => 1, _ => 2 }]));
        }
    }
    let profile = p.agent.as_ref().and_then(|a| a.config_dir.as_deref()).map(profile_name).unwrap_or_default();
    let running = p.marks.last().filter(|k| k.out_start.is_some() && k.exit.is_none() && !k.command.is_empty())
        .and_then(|k| Some(json!([k.command, k.started?.elapsed().as_secs()]))).unwrap_or(Value::Null);
    let meta = json!({
        "id": id, "x": r.x, "y": r.y, "w": r.w, "h": r.h, "floating": floating,
        "title": p.title, "cwd": p.cwd, "domain": p.domain, "private": p.private,
        "state": p.agent.as_ref().map(|a| a.state.clone()).unwrap_or_default(),
        "agent": p.agent.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
        "attention": p.attention,
        "bell": p.bell_at.is_some_and(|b| b.elapsed() < Duration::from_millis(300)),
        "scroll": offset, "history": history,
        "app_cursor": mode.contains(TermMode::APP_CURSOR),
        "alt_screen": mode.contains(TermMode::ALT_SCREEN),
        // App pediu o mouse (vim, htop, TUIs): a GUI repassa cliques em SGR.
        "mouse": mode.intersects(TermMode::MOUSE_MODE) && mode.contains(TermMode::SGR_MOUSE),
        "mouse_motion": mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION),
        "cursor": cur, "blocks": blocks, "ticks": ticks, "images": images,
        "sticky": sticky, "input": input, "ports": p.ports, "recording": p.rec.is_some(),
        "queued": p.queue.len(),
        "todo": p.agent.as_ref().and_then(|a| Some([a.todo_done?, a.todo_total?])),
        "progress": p.progress, "profile": profile, "running": running,
        "tokens": p.agent.as_ref().and_then(|a| a.context_tokens),
        "session": p.agent.as_ref().and_then(|a| a.session.clone()),
        "config_dir": p.agent.as_ref().and_then(|a| a.config_dir.clone()),
    });
    PaneOut { id, w: r.w, h: r.h, meta, rows }
}

/// Imagens visiveis: [id, linha do topo (pode ser negativa), coluna,
/// colunas, linhas, largura px, altura px], achadas pelas marcas na grade.
/// Pane sem imagem nao varre nada.
fn pane_images(p: &Pane, h: u16) -> Value {
    let vt = p.vt();
    if vt.gfx.images.is_empty() { return Value::Null; }
    let t = &vt.term;
    let (cols, screen, offset) = (t.columns(), t.screen_lines(), t.grid().display_offset() as i32);
    let mut out: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for i in 0..(h as usize).min(screen) {
        let row = &t.grid()[Line(i as i32 - offset)];
        for c in 0..cols {
            let Some(l) = row[Column(c)].hyperlink() else { continue };
            let Some((id, r, w, hh)) = vt.gfx.parse_marker(l.uri()) else { continue };
            let Some(img) = vt.gfx.images.get(&id) else { continue };
            let top = i as i64 - r as i64;
            // A mesma colocacao aparece em varias linhas: uma vez so.
            if seen.insert((id, top, c)) { out.push(json!([id, top, c, w, hh, img.w, img.h])); }
        }
    }
    if out.is_empty() { Value::Null } else { Value::Array(out) }
}

/// ".claude-trabalho" -> "trabalho"; ".claude" -> "pessoal".
fn profile_name(dir: &str) -> String {
    let base = dir.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("");
    let p = base.trim_start_matches(".claude").trim_start_matches(['-', '_']);
    if p.is_empty() { "pessoal".into() } else { p.to_string() }
}

fn frame(srv: &Arc<Server>, m: &mut Mux, client: &str) -> Result<FrameOut, String> {
    let wi = client_ws(m, srv, client)?;
    if clear_seen(m) { srv.notify(); }
    let (cols, rows) = m.size;
    let area = Rect { x: 0, y: 0, w: cols.max(2), h: rows.max(2) };
    let ws = &m.workspaces[wi];
    let tab = &ws.tabs[ws.active];
    let mut rects = Vec::new();
    if tab.zoomed && tab.root.contains(tab.active) { rects.push((tab.active, area)); } else { tab.root.layout(area, &mut rects); }
    let float = tab.floating.filter(|_| tab.float_visible).map(|f| {
        let (w, h) = ((cols as f32 * 0.8) as u16, (rows as f32 * 0.8) as u16);
        (f, Rect { x: cols.saturating_sub(w) / 2, y: rows.saturating_sub(h) / 2, w: w.max(10), h: h.max(4) })
    });
    // Cabecalho por pane: uma linha acima de cada um (a GUI desenha).
    let header = match m.cfg.pane_header.as_str() { "always" => true, "off" => false, _ => rects.len() > 1 };
    if header {
        for (_, r) in rects.iter_mut() { if r.h > 3 { r.y += 1; r.h -= 1; } }
    }
    let active = tab.active;
    let ws_name = ws.name.clone();
    let tabs: Vec<Value> = ws.tabs.iter().enumerate().map(|(i, t)| {
        let (state, attention) = tab_state(m, t);
        let p = m.panes.get(&t.active);
        let agent = t.all().iter().filter_map(|id| m.panes.get(id)?.agent.as_ref()).next().cloned();
        let progress = t.all().iter().filter_map(|id| m.panes.get(id)?.progress).max_by_key(|x| x.1);
        json!({
            "index": i + 1, "id": t.id, "pinned": t.pinned, "title": t.title, "active": i == ws.active, "color": t.color,
            "pane_title": p.map(|p| p.title.clone()).unwrap_or_default(),
            "cwd": p.map(|p| p.cwd.clone()).unwrap_or_default(),
            "domain": p.map(|p| p.domain.clone()).unwrap_or_default(),
            "state": state, "attention": attention,
            // Progresso do plano de qualquer agente da aba (nao so do pane ativo).
            "todo": t.all().iter().filter_map(|id| m.panes.get(id)?.agent.as_ref()).find_map(|a| Some([a.todo_done?, a.todo_total?])),
            "pane": t.active, "progress": progress,
            "loop": t.all().iter().find_map(|id| m.loops.get(id)).map(|l| l.label()).unwrap_or_default(),
            "agent": agent.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
            "profile": agent.as_ref().and_then(|a| a.config_dir.as_deref()).map(profile_name).unwrap_or_default(),
            "prompt": agent.as_ref().and_then(|a| a.prompt.clone()),
            "step": agent.as_ref().and_then(|a| a.step.clone()),
            "changes": t.all().iter().filter_map(|id| m.panes.get(id).filter(|p| p.agent.is_some()))
                .find_map(|p| m.changes.get(&p.cwd)).filter(|c| c.files > 0).map(|c| json!([c.files, c.add, c.del])),
        })
    }).collect();
    let workspaces: Vec<String> = m.workspaces.iter().map(|w| w.name.clone()).collect();
    // Estado de cada workspace (o pior das abas): o seletor e a barra lateral marcam.
    let ws_states: serde_json::Map<String, Value> = m.workspaces.iter().map(|w| {
        let (st, att) = w.tabs.iter().map(|t| tab_state(m, t)).fold((String::new(), false), |(b, a), (s, x)| (worst_state(b, s), a || x));
        (w.name.clone(), json!([st, att]))
    }).collect();
    let mut counts = HashMap::from([("working", 0), ("blocked", 0), ("done", 0), ("idle", 0)]);
    for p in m.panes.values() {
        if let Some(a) = &p.agent { if let Some(c) = counts.get_mut(a.state.as_str()) { *c += 1; } }
    }
    let cap = (m.cfg.scrollback, m.cfg.scrollback_mb, m.cfg.secret_mask);
    let mut panes = Vec::new();
    // PiP: pane de outra aba, pequeno no canto de baixo a direita.
    let pip = m.pip.filter(|id| m.panes.contains_key(id) && !rects.iter().any(|(r, _)| r == id) && float.is_none_or(|(f, _)| f != *id)).map(|id| {
        let (w, h) = (((cols as f32 * 0.38) as u16).max(30).min(cols.saturating_sub(4)), ((rows as f32 * 0.32) as u16).max(8).min(rows.saturating_sub(2)));
        (id, Rect { x: cols.saturating_sub(w + 2), y: rows.saturating_sub(h + 1), w, h })
    });
    let list: Vec<(Id, Rect, bool)> = rects.into_iter().map(|(i, r)| (i, r, false)).chain(float.map(|(i, r)| (i, r, true))).chain(pip.map(|(i, r)| (i, r, true))).collect();
    for (id, r, fl) in list {
        let Some(p) = m.panes.get_mut(&id) else { continue };
        let mut v = pane_json(p, id, r, fl, cap);
        v.meta["header"] = json!(header && !fl && r.y > 0);
        if pip.is_some_and(|(x, _)| x == id) { v.meta["pip"] = json!(true); }
        if p.reveal_until.is_some_and(|t| t > Instant::now()) { v.meta["revealed"] = json!(true); }
        panes.push(v);
    }
    // Token novo na tela: aviso (uma vez por token).
    let found: Vec<(Id, Vec<String>)> = m.panes.iter_mut().filter(|(_, p)| !p.secrets_new.is_empty()).map(|(id, p)| (*id, std::mem::take(&mut p.secrets_new))).collect();
    for (id, toks) in found {
        let title = "Segredo na tela".to_string();
        let body = format!("{} no pane {id}. Ele aparece mascarado na tela, nas gravacoes e no que vai para agentes. Se nao era para aparecer, troque o token.",
            toks.iter().map(|t| format!("{t}…")).collect::<Vec<_>>().join(", "));
        m.inbox.push(json!({"kind": "security", "pane": id, "title": title, "body": body, "color": "blocked"}));
        crate::gui::toast_card(&title, &body, &[("Abrir".into(), format!("duck://focus/{id}"))], Some("blocked"));
    }
    let approvals: Vec<&Approval> = m.approvals.iter().filter(|a| a.decided.is_none()).collect();
    let head = json!({
        "workspace": ws_name, "workspaces": workspaces, "ws_states": ws_states, "tabs": tabs,
        "active_pane": active, "cols": cols, "rows": rows,
        "agents": counts, "clipboard": [m.clipboard.0, m.clipboard.1],
        "closed": m.closed.len(),
        "approvals": approvals, "resurrect": m.resurrect, "recovered": m.recovered, "inbox_unread": m.inbox.unread(),
        "tokens": m.panes.values().filter_map(|p| p.agent.as_ref()?.session_tokens).sum::<u64>(),
        "ports": m.panes.values().flat_map(|p| p.ports.iter().copied()).collect::<std::collections::BTreeSet<u16>>(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    Ok(FrameOut { head, panes })
}

/// O que o cliente ja tem de cada pane: tamanho e hash de cada linha.
type Sent = HashMap<Id, (u16, u16, Vec<u64>)>;

/// Frame em JSON para um cliente. Pane novo (ou de outro tamanho) vai com a
/// tela inteira (`lines`); senao so as linhas que mudaram (`rows`) e, para
/// cliente que entende (`shift`), quantas linhas a tela subiu: a saida
/// rolando nao reenvia a tela toda. `"t"` vai primeiro: a GUI parseia direto.
fn encode(f: &FrameOut, sent: &mut Sent, shift_ok: bool) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(16 << 10);
    out.extend_from_slice(br#"{"t":"frame","panes":["#);
    for (n, p) in f.panes.iter().enumerate() {
        if n > 0 { out.push(b','); }
        let meta = serde_json::to_vec(&p.meta).unwrap_or_else(|_| b"{}".to_vec());
        out.extend_from_slice(&meta[..meta.len() - 1]);
        if meta.len() > 2 { out.push(b','); }
        let cur: Vec<u64> = p.rows.iter().map(|r| r.hash).collect();
        match sent.get(&p.id).filter(|(w, h, prev)| *w == p.w && *h == p.h && prev.len() == cur.len()) {
            Some((_, _, prev)) => {
                let (shift, send) = plan_rows(prev, &cur, shift_ok);
                if shift > 0 { let _ = write!(out, r#""shift":{shift},"#); }
                out.extend_from_slice(br#""rows":{"#);
                for (k, i) in send.iter().enumerate() {
                    if k > 0 { out.push(b','); }
                    let _ = write!(out, r#""{i}":"#);
                    out.extend_from_slice(p.rows[*i].json.as_bytes());
                }
                out.push(b'}');
            }
            None => {
                out.extend_from_slice(br#""lines":["#);
                for (k, r) in p.rows.iter().enumerate() {
                    if k > 0 { out.push(b','); }
                    out.extend_from_slice(r.json.as_bytes());
                }
                out.push(b']');
            }
        }
        out.push(b'}');
        sent.insert(p.id, (p.w, p.h, cur));
    }
    sent.retain(|id, _| f.panes.iter().any(|p| p.id == *id));
    out.extend_from_slice(b"]");
    let head = serde_json::to_vec(&f.head).unwrap_or_else(|_| b"{}".to_vec());
    if head.len() > 2 { out.push(b','); out.extend_from_slice(&head[1..]); } else { out.push(b'}'); }
    out
}

/// Linhas a mandar para quem tem `prev` e precisa de `cur`: (quantas linhas
/// subir antes, indices a reenviar). Sobe so se economiza linhas; tudo o que
/// nao bate depois de subir vai, entao qualquer deslocamento escolhido da a
/// tela certa.
fn plan_rows(prev: &[u64], cur: &[u64], shift_ok: bool) -> (usize, Vec<usize>) {
    let h = cur.len().min(prev.len());
    let score = |k: usize| (0..h - k).filter(|&i| cur[i] == prev[i + k]).count();
    let mut best = (0, score(0));
    if shift_ok && best.1 < h {
        let mut tried = vec![false; h];
        // Candidatos: onde as primeiras linhas de agora estavam antes.
        for i in 0..h.min(6) {
            for j in i + 1..h {
                let k = j - i;
                if prev[j] != cur[i] || tried[k] { continue; }
                tried[k] = true;
                let sc = score(k);
                if sc > best.1 { best = (k, sc); }
            }
        }
    }
    let k = best.0;
    (k, (0..cur.len()).filter(|&i| i + k >= h || cur[i] != prev[i + k]).collect())
}

// ------------------------------------------------------------------ comandos

fn arg_id(a: &Value, k: &str) -> Option<Id> {
    a.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
}
fn arg_str<'a>(a: &'a Value, k: &str) -> Option<&'a str> { a.get(k).and_then(|v| v.as_str()) }

/// Workspace e aba onde o pane mora.
fn locate(m: &Mux, id: Id) -> Option<(usize, usize)> {
    for (wi, w) in m.workspaces.iter().enumerate() {
        for (ti, t) in w.tabs.iter().enumerate() {
            if t.has(id) { return Some((wi, ti)); }
        }
    }
    None
}

/// Pane alvo: `pane` explicito, senao o ativo da janela do cliente.
fn target(srv: &Arc<Server>, m: &mut Mux, a: &Value) -> Result<Id, String> {
    if let Some(id) = arg_id(a, "pane") {
        return if m.panes.contains_key(&id) { Ok(id) } else { Err(format!("pane {id} nao existe")) };
    }
    let client = arg_str(a, "client").unwrap_or("cli").to_string();
    let wi = client_ws(m, srv, &client)?;
    let w = &m.workspaces[wi];
    Ok(w.tabs[w.active].active)
}

/// Quem chamou a API: None = o dono (GUI ou CLI fora de um pane).
#[derive(Clone, Copy)]
struct Caller(Option<Id>);

const READ_CMDS: [&str; 19] = ["ping", "list", "read", "states", "events", "frame", "doctor", "grep", "last-output", "wait", "last-failure", "history", "blocks", "block-output", "search-all", "agents", "why", "queue-ls", "image"];
const MUTATING_PANE: [&str; 10] = ["send", "paste", "close", "scroll", "set-state", "clear-attention", "private", "queue-rm", "queue-up", "queue-now"];

fn is_descendant(m: &Mux, id: Id, of: Id) -> bool {
    let mut cur = Some(id);
    let mut hops = 0;
    while let Some(c) = cur {
        if c == of { return true; }
        cur = m.panes.get(&c).and_then(|p| p.parent);
        hops += 1;
        if hops > 64 { break; }
    }
    false
}

/// Escopo da API para chamadas vindas de um pane (cfg.api_scope).
fn check_scope(m: &Mux, caller: Caller, cmd: &str, a: &Value) -> Result<(), String> {
    let Some(me) = caller.0 else { return Ok(()) };
    if READ_CMDS.contains(&cmd) {
        // Pane privado nao e lido por outro pane.
        if ["read", "grep", "last-output", "frame", "last-failure", "block-output", "search-all"].contains(&cmd) {
            if let Some(t) = arg_id(a, "pane") {
                if t != me && m.panes.get(&t).is_some_and(|p| p.private) { return Err("pane privado".into()); }
            }
        }
        return Ok(());
    }
    // set-state no proprio pane e o hook do agente: sempre pode.
    if cmd == "set-state" && arg_id(a, "pane").is_none_or(|t| t == me) { return Ok(()); }
    // Aprovar e do usuario: um agente nao libera o proprio pedido nem a
    // mensagem que chegou de outro computador.
    if cmd == "approve" { return Err("so o usuario aprova (janela ou toast)".into()); }
    match m.cfg.api_scope.as_str() {
        "read" => Err(format!("api_scope=read: o pane {me} so pode ler")),
        "children" => {
            if MUTATING_PANE.contains(&cmd) {
                let t = arg_id(a, "pane").unwrap_or(me);
                if t != me && !is_descendant(m, t, me) {
                    return Err(format!("api_scope=children: o pane {t} nao foi criado pelo pane {me}"));
                }
            }
            if ["kill-server", "reload", "delete-state", "workspace", "rename-workspace"].contains(&cmd) {
                return Err(format!("api_scope=children: '{cmd}' nao e permitido a um pane"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Acao destrutiva pedida por um agente: o usuario confirma na janela.
fn needs_approval(m: &Mux, caller: Caller, cmd: &str, a: &Value) -> Option<String> {
    let me = caller.0?;
    if !m.cfg.confirm_agent_actions { return None; }
    match cmd {
        "kill-server" => Some(format!("O pane {me} quer ENCERRAR o server (fecha todos os shells).")),
        "close" => {
            let t = arg_id(a, "pane")?;
            (t != me && !is_descendant(m, t, me)).then(|| {
                let title = m.panes.get(&t).map(|p| p.title.clone()).unwrap_or_default();
                format!("O pane {me} quer fechar o pane {t} ({title}).")
            })
        }
        "send" | "paste" | "queue-now" => {
            let t = arg_id(a, "pane")?;
            let busy = m.panes.get(&t).and_then(|p| p.agent.as_ref()).is_some_and(|ag| ag.state == "working");
            (t != me && busy && !is_descendant(m, t, me)).then(|| {
                let text: String = clean(arg_str(a, "text").unwrap_or(""), 120);
                format!("O pane {me} quer digitar no agente do pane {t} (trabalhando): {text}")
            })
        }
        _ => None,
    }
}

fn audit(m: &Mux, caller: Caller, a: &Value) {
    if !m.cfg.audit { return; }
    let Some(line) = audit_line(caller, a) else { return };
    let p = proto::data_dir().join("audit.log");
    if std::fs::metadata(&p).map(|x| x.len() > 4 << 20).unwrap_or(false) {
        let _ = std::fs::rename(&p, proto::data_dir().join("audit.log.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{line}");
    }
}

/// Linha do audit.log (None: nao audita).
fn audit_line(caller: Caller, a: &Value) -> Option<Value> {
    let cmd = arg_str(a, "cmd").unwrap_or("");
    // Do celular vai tudo, leitura inclusive (caller = "mobile:<nome>").
    let via = arg_str(a, "via").filter(|v| v.starts_with("mobile:")).map(String::from);
    if via.is_none() && (READ_CMDS.contains(&cmd) || ["subscribe", "resize", "window-focus", "theme-mode", "ext-send"].contains(&cmd)) { return None; }
    // A GUI digitando nao e auditoria; agentes e scripts sao.
    if arg_str(a, "client").is_some_and(|c| c.starts_with("gui-")) { return None; }
    let mut a = a.clone();
    if let Some(t) = a.get_mut("text") { *t = json!(clean(t.as_str().unwrap_or(""), 200)); }
    // Arquivo (file-put) e token (push-token) nao vao para o log.
    if let Some(d) = a.get_mut("data") { *d = json!(format!("<{} bytes base64>", d.as_str().map(str::len).unwrap_or(0))); }
    if let Some(t) = a.get_mut("token") { *t = json!(crate::secure::short(t.as_str().unwrap_or(""))); }
    let mut line = json!({"ts": now_secs(), "caller_pane": caller.0, "req": a});
    if let Some(v) = via { line["caller"] = json!(v); }
    Some(line)
}

fn wait_approval(srv: &Arc<Server>, id: u64, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        {
            let mut m = srv.lock();
            if let Some(d) = m.approvals.iter().find(|x| x.id == id).and_then(|x| x.decided) {
                m.approvals.retain(|x| x.id != id);
                return d;
            }
            if start.elapsed() > timeout {
                m.approvals.retain(|x| x.id != id);
                return false;
            }
        }
        let g = srv.gen.lock().unwrap_or_else(|e| e.into_inner());
        let _ = srv.cv.wait_timeout(g, Duration::from_millis(500));
    }
}

fn handle(srv: &Arc<Server>, a: &Value, caller: Caller) -> Result<Value, String> {
    let cmd = arg_str(a, "cmd").ok_or("falta cmd")?;
    {
        let mut m = srv.lock();
        check_scope(&m, caller, cmd, a)?;
        audit(&m, caller, a);
        if let Some(text) = needs_approval(&m, caller, cmd, a) {
            let id = ask(&mut m, "action", caller.0.unwrap_or(0), text, String::new());
            drop(m);
            srv.notify();
            if !wait_approval(srv, id, Duration::from_secs(120)) { return Err("negado pelo usuario".into()); }
        }
    }
    // Comandos que bloqueiam nao podem segurar o lock.
    if cmd == "wait" { return wait(srv, a); }
    if cmds::handles(cmd) { return cmds::run(srv, a, caller, cmd); }
    // Diff de um arquivo: git fora do lock.
    if cmd == "changes" && a.get("file").is_some() { return cmds::diff(srv, a); }
    let mut m = srv.lock();
    let m = &mut *m;
    let r = match cmd {
        "ping" => proto::ok(json!({"version": env!("CARGO_PKG_VERSION"), "pid": std::process::id()})),
        "doctor" => proto::ok(json!({
            "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(),
            "panes": m.panes.len(), "workspaces": m.workspaces.len(),
            "hosts_vivos": ptyhost::alive().len(), "recuperados_no_start": m.recovered,
            "config": config::config_path(), "config_existe": config::config_path().exists(),
            "log": proto::data_dir().join("server.log"), "audit": proto::data_dir().join("audit.log"),
            "estado": proto::state_dir(), "api_scope": m.cfg.api_scope, "clipboard_write": m.cfg.clipboard_write,
            "shell_integration": m.cfg.shell_integration,
        })),
        "list" => {
            let ws: Vec<Value> = m.workspaces.iter().map(|w| json!({
                "name": w.name, "active_tab": w.active,
                "tabs": w.tabs.iter().map(|t| json!({
                    "id": t.id, "title": t.title, "active_pane": t.active, "color": t.color,
                    "panes": t.all().iter().filter_map(|id| m.panes.get(id).map(|p| json!({
                        "id": id, "title": p.title, "cwd": p.cwd, "domain": p.domain,
                        "agent": p.agent, "attention": p.attention, "parent": p.parent,
                        "floating": t.floating == Some(*id), "private": p.private,
                        "idle_secs": p.last_output.elapsed().as_secs(),
                        // Comando rodando agora (shell integration): a atualizacao automatica espera.
                        "running": p.marks.last().is_some_and(|k| k.out_start.is_some() && k.exit.is_none() && !k.command.is_empty()),
                        "loop": m.loops.get(id).map(|l| l.label()),
                    }))).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            })).collect();
            proto::ok(json!({"workspaces": ws}))
        }
        "image" => {
            // Bytes de uma imagem do pane (PNG em base64), uma vez por imagem: o
            // frame so diz onde ela esta.
            let id = target(srv, m, a)?;
            let img_id = a.get("id").and_then(|v| v.as_u64()).ok_or("falta o id da imagem")? as u32;
            let (w, h, png) = {
                let vt = m.panes[&id].vt();
                let img = vt.gfx.images.get(&img_id).ok_or("imagem nao encontrada")?;
                (img.w, img.h, img.png.clone())
            };
            use base64::Engine;
            proto::ok(json!({"w": w, "h": h, "png": base64::engine::general_purpose::STANDARD.encode(&*png)}))
        }
        "frame" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let f = frame(srv, m, &client)?;
            serde_json::from_slice(&encode(&f, &mut Sent::new(), false)).map_err(|e| e.to_string())?
        }
        "resize" => {
            let c = a.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16;
            let r = a.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16;
            m.size = (c.max(2), r.max(2));
            // Tamanho da celula em pixels: imagens (quantas celulas ocupam), a
            // resposta ao CSI 14t e o TIOCGWINSZ dos shells (chafa, icat).
            let cw = a.get("cell_w").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let ch = a.get("cell_h").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            if cw >= 1.0 && ch >= 1.0 && (cw, ch) != m.cell {
                m.cell = (cw, ch);
                for p in m.panes.values_mut() {
                    p.vt().gfx.cell = (cw, ch);
                    // O mesmo tamanho em celulas: o pty fica sabendo dos pixels.
                    if p.cols > 0 { let _ = p.io.send(Io::Resize(p.cols, p.rows, cw.round() as u16, ch.round() as u16)); }
                }
            }
            proto::ok(json!({}))
        }
        "window-focus" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let f = a.get("focused").and_then(|v| v.as_bool()).unwrap_or(true);
            client_ws(m, srv, &client)?;
            m.clients.get_mut(&client).unwrap().focused = f;
            proto::ok(json!({}))
        }
        "raise" => {
            // Toast "Abrir": a janela vem para a frente.
            let p = arg_id(a, "pane").unwrap_or(0);
            emit(m, "raise", p);
            proto::ok(json!({}))
        }
        "theme-mode" => {
            m.light = arg_str(a, "mode") == Some("light");
            proto::ok(json!({}))
        }
        "approve" => {
            let id = a.get("id").and_then(|v| v.as_u64()).ok_or("falta id")?;
            let ok = a.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let Some(ap) = m.approvals.iter_mut().find(|x| x.id == id) else { return Err("pedido nao existe".into()) };
            ap.decided = Some(ok);
            let (kind, pane, payload) = (ap.kind.clone(), ap.pane, ap.payload.clone());
            if ok && kind == "clipboard" {
                m.clipboard.0 += 1;
                m.clipboard.1 = payload.clone();
            }
            if ok && kind == "peer" {
                if let Some(p) = m.panes.get_mut(&pane) { queue_or_deliver(p, payload.clone()); }
            }
            if ok && kind == "pair" {
                if let Err(e) = pair_accept(srv, m, &payload) { proto::log(&format!("peers: aceite falhou: {e}")); }
            }
            if kind == "file" {
                let p: Value = serde_json::from_str(&payload).unwrap_or_default();
                let tmp = std::path::PathBuf::from(p["tmp"].as_str().unwrap_or(""));
                if ok {
                    let name = p["name"].as_str().unwrap_or("arquivo").to_string();
                    let msg = match accept_file(&tmp, &name) { Ok(d) => format!("{name} salvo em {}", d.display()), Err(e) => format!("{name}: {e}") };
                    m.inbox.push(json!({"kind": "peer", "pane": 0, "title": format!("Arquivo de {}", p["from"].as_str().unwrap_or("?")), "body": msg, "color": "done"}));
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
            // Clipboard ninguem espera: sai ja. Acao: quem pediu le e remove.
            m.approvals.retain(|x| x.decided.is_none() || x.kind == "action");
            proto::ok(json!({}))
        }
        "spawn" => {
            let wh = arg_str(a, "where").unwrap_or("tab");
            let o = SpawnOpts {
                cwd: arg_str(a, "cwd").map(String::from),
                cmd: a.get("argv").and_then(parse_argv),
                domain: arg_str(a, "domain").filter(|d| !d.is_empty()).map(String::from),
                text: None,
                parent: caller.0,
            };
            let focus = a.get("focus").and_then(|v| v.as_bool()).unwrap_or(true);
            let new = spawn_into(srv, m, a, wh, o, focus)?;
            if let Some(t) = arg_str(a, "type").filter(|t| !t.is_empty()) {
                // Digita no shell novo quando ele terminar de subir (oh-my-posh, profile).
                let (s2, line) = (srv.clone(), format!("{t}\r"));
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(2500));
                    if let Some(p) = s2.lock().panes.get(&new) { p.write(line.as_bytes()); }
                });
            }
            proto::ok(json!({"pane": new}))
        }
        "send" => {
            let id = target(srv, m, a)?;
            let mut text = arg_str(a, "text").unwrap_or("").to_string();
            if a.get("enter").and_then(|v| v.as_bool()).unwrap_or(false) { text.push('\r'); }
            let p = m.panes.get_mut(&id).unwrap();
            { let mut vt = p.vt(); if vt.term.grid().display_offset() != 0 { vt.term.scroll_display(Scroll::Bottom); } }
            p.write(text.as_bytes());
            proto::ok(json!({}))
        }
        "paste" => {
            let id = target(srv, m, a)?;
            // Colar com seguranca: sem caracteres de controle (so tab/linha).
            let text: String = arg_str(a, "text").unwrap_or("").replace("\r\n", "\n")
                .chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect::<String>().replace('\n', "\r");
            let p = m.panes.get_mut(&id).unwrap();
            let bracketed = p.vt().term.mode().contains(TermMode::BRACKETED_PASTE);
            let data = if bracketed { format!("\x1b[200~{text}\x1b[201~") } else { text };
            p.vt().term.scroll_display(Scroll::Bottom);
            p.write(data.as_bytes());
            proto::ok(json!({}))
        }
        "read" => {
            let id = target(srv, m, a)?;
            let n = a.get("lines").and_then(|v| v.as_u64()).map(|v| v as usize);
            let p = &m.panes[&id];
            let n = if a.get("all").and_then(|v| v.as_bool()).unwrap_or(false) { None } else { Some(n.unwrap_or(p.rows as usize)) };
            let text = pane_text(&p.vt().term, n);
            // Quem le pela API (agente, script num pane) recebe sem segredos.
            let text = if caller.0.is_some() { scrub(m, text) } else { text };
            proto::ok(json!({"pane": id, "text": text}))
        }
        "last-output" => {
            let id = target(srv, m, a)?;
            m.panes.get_mut(&id).unwrap().resolve_marks();
            let p = &m.panes[&id];
            let k = p.marks.iter().rev().find(|k| k.out_start.is_some() && k.out_end.is_some())
                .ok_or("nenhum comando terminado neste pane (a shell integration esta ligada?)")?;
            let text = abs_text(&p.vt().term, k.out_start.unwrap(), k.out_end.unwrap());
            let text = if caller.0.is_some() { scrub(m, text) } else { text };
            proto::ok(json!({"pane": id, "text": text, "exit": k.exit, "ms": k.dur_ms}))
        }
        "blocks" => {
            // Comandos do pane (shell integration): texto, exit, duracao, linhas.
            let id = target(srv, m, a)?;
            let p = m.panes.get_mut(&id).unwrap();
            p.resolve_marks();
            let list: Vec<Value> = p.marks.iter().map(|k| json!({"cmd": k.command, "exit": k.exit, "ms": k.dur_ms,
                "prompt": k.prompt, "input": k.input, "out_start": k.out_start, "out_end": k.out_end})).collect();
            let vt = p.vt();
            proto::ok(json!({"pane": id, "history": vt.term.history_size(), "offset": vt.term.grid().display_offset(), "blocks": list}))
        }
        "last-failure" => {
            let id = target(srv, m, a)?;
            m.panes.get_mut(&id).unwrap().resolve_marks();
            let p = &m.panes[&id];
            let k = p.marks.iter().rev().find(|k| k.exit.is_some_and(|e| e != 0) && k.out_start.is_some())
                .ok_or("nenhum comando falhou neste pane (a shell integration esta ligada?)")?;
            let text = abs_text(&p.vt().term, k.out_start.unwrap(), k.out_end.unwrap_or(k.out_start.unwrap() + 200));
            proto::ok(json!({"pane": id, "command": scrub(m, k.command.clone()), "exit": k.exit, "output": scrub(m, text), "cwd": p.cwd, "domain": p.domain}))
        }
        "history" => {
            // Mais recentes primeiro, sem repetir comando; filtros opcionais.
            let cwd = arg_str(a, "cwd");
            let prefix = arg_str(a, "prefix").unwrap_or("");
            let only_ok = a.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            let limit = a.get("limit").and_then(|v| v.as_u64()).unwrap_or(500) as usize;
            let mut seen = std::collections::HashSet::new();
            let out: Vec<&Value> = m.history.iter().rev()
                .filter(|h| cwd.is_none_or(|c| h["cwd"].as_str() == Some(c)))
                .filter(|h| !only_ok || h["exit"] == 0)
                .filter(|h| h["cmd"].as_str().is_some_and(|c| c.starts_with(prefix)))
                .filter(|h| seen.insert(h["cmd"].as_str().unwrap_or("").to_string()))
                .take(limit).collect();
            proto::ok(json!({"history": out}))
        }
        // Mensagem para outro computador: o server prepara (conversa, limite,
        // segredos mascarados); quem envia pela rede e a CLI (sem travar o server).
        "peer-out" => {
            let peer = arg_str(a, "peer").ok_or("falta peer")?.to_string();
            let addr = m.cfg.peers.iter().find(|(n, _)| *n == peer).map(|(_, a)| a.clone()).ok_or_else(|| {
                let known: Vec<&str> = m.cfg.peers.iter().map(|(n, _)| n.as_str()).collect();
                format!("peer desconhecido: {peer} (conhecidos: {}; peers = {{ {peer} = 'ip:porta' }} na config)", known.join(", "))
            })?;
            let text = arg_str(a, "text").filter(|t| !t.trim().is_empty()).ok_or("falta text")?.chars().take(PEER_MAX_TEXT).collect();
            let text = scrub(m, text);
            let max = m.cfg.peer_max_hops;
            let conv = arg_str(a, "conv").map(|c| clean(c, 16)).filter(|c| !c.is_empty()).unwrap_or_else(|| crate::secure::random_hex(4));
            if m.peers.closed.contains(&conv) { return Err(format!("conversa {conv} encerrada (painel Computadores > Conversas)")); }
            let from = m.cfg.peer_name.clone();
            let c = m.convs.entry(conv.clone()).or_insert_with(|| Conv { peer: peer.clone(), ..Default::default() });
            if c.hops >= max { return Err(format!("conversa {conv}: limite de {max} idas e voltas. Peça ao usuário para continuar.")); }
            c.hops += 1;
            if caller.0.is_some() { c.local_pane = caller.0; }
            proto::ok(json!({"addr": addr, "from": from, "conv": conv, "hops": c.hops, "to": c.remote_pane, "reply_pane": c.local_pane, "text": text}))
        }
        // Pedido de conexao feito pela CLI/janela: o server consulta o outro
        // ate ele aceitar (pair_poll_loop) e recebe o pair_done.
        "peer-pending" => {
            let key = arg_str(a, "key").filter(|k| k.len() == 64).ok_or("falta key")?.to_string();
            let addr = arg_str(a, "addr").ok_or("falta addr")?.to_string();
            m.peers.pending_out.insert(key, (addr, Instant::now()));
            proto::ok(json!({}))
        }
        "peer-pending-cancel" => {
            match arg_str(a, "key") { Some(k) => { m.peers.pending_out.remove(k); } None => m.peers.pending_out.clear() }
            proto::ok(json!({}))
        }
        // A CLI pareou ou mudou enderecos: le de novo so a lista de pareados.
        "peers-reload" => {
            m.cfg.peers = config::load_config().0.peers;
            proto::ok(json!({}))
        }
        "peer-invite" => {
            let code = crate::secure::random_hex(5);
            m.peers.invites.retain(|_, t| Instant::now() < *t);
            m.peers.invites.insert(code.clone(), Instant::now() + Duration::from_secs(10 * 60));
            let port = crate::peer::port_of(&m.cfg.peer_listen);
            let mut addrs: Vec<String> = vec![];
            if !m.cfg.peer_listen.is_empty() {
                if crate::peer::listens_all(&m.cfg.peer_listen) {
                    if let Some(ip) = crate::peer::local_ip() { addrs.push(format!("{ip}:{port}")); }
                    for i in crate::peer::interfaces() { let a = format!("{}:{port}", i.ip); if !addrs.contains(&a) { addrs.push(a); } }
                } else if let Some(a) = crate::peer::advertised(&m.cfg.peer_listen) { addrs.push(a); }
            }
            if !m.cfg.peer_relay.is_empty() { addrs.push(format!("relay:{}", m.cfg.peer_relay)); }
            if addrs.is_empty() { return Err("este computador nao escuta nem usa relay: ligue no painel Computadores".into()); }
            let s = crate::peer::invite_string(&m.cfg.peer_name, &addrs, &code, &crate::secure::my_key());
            proto::ok(json!({"code": code, "invite": s, "minutes": 10}))
        }
        "peers-state" => {
            let pending: Vec<Value> = m.peers.pending_out.iter().map(|(k, (a, t))| json!({"key": k, "addr": a, "secs": t.elapsed().as_secs()})).collect();
            let asks: Vec<Value> = m.approvals.iter().filter(|x| x.decided.is_none() && (x.kind == "pair" || x.kind == "file"))
                .map(|x| json!({"id": x.id, "kind": x.kind, "text": x.text})).collect();
            let relay = m.peers.relay.lock().unwrap().clone();
            let invites = m.peers.invites.values().filter(|t| Instant::now() < **t).count();
            proto::ok(json!({"pending": pending, "asks": asks, "seen": m.peers.seen, "relay": relay, "invites": invites, "key": crate::secure::my_key()}))
        }
        "convs" => {
            let max = m.cfg.peer_max_hops;
            let mut list: Vec<Value> = m.convs.iter().map(|(id, c)| json!({"conv": id, "peer": c.peer, "hops": c.hops, "max": max,
                "local_pane": c.local_pane, "remote_pane": c.remote_pane, "closed": m.peers.closed.contains(id)})).collect();
            list.sort_by(|a, b| a["peer"].as_str().cmp(&b["peer"].as_str()).then(a["conv"].as_str().cmp(&b["conv"].as_str())));
            proto::ok(json!({"convs": list}))
        }
        "conv-close" => {
            let conv = arg_str(a, "conv").map(|c| clean(c, 16)).filter(|c| !c.is_empty()).ok_or("falta conv")?;
            m.convs.remove(&conv);
            m.peers.closed.insert(conv);
            proto::ok(json!({}))
        }
        "queue" => {
            let id = target(srv, m, a)?;
            let text = arg_str(a, "text").ok_or("falta text")?.to_string();
            let p = m.panes.get_mut(&id).unwrap();
            if queue_or_deliver(p, text) { proto::ok(json!({"delivered": true})) }
            else { proto::ok(json!({"queued": p.queue.len()})) }
        }
        "queue-ls" => {
            let id = target(srv, m, a)?;
            proto::ok(json!({"pane": id, "queue": m.panes[&id].queue}))
        }
        "queue-rm" | "queue-up" | "queue-now" => {
            // index 0-based; o "now" sem index entrega o primeiro.
            let id = target(srv, m, a)?;
            let i = a.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let p = m.panes.get_mut(&id).unwrap();
            let op = cmd.trim_start_matches("queue-");
            let taken = queue_op(&mut p.queue, op, i)?;
            // Entregar agora: sem esperar o agente parar (o usuario mandou).
            if op == "now" { if let Some(t) = &taken { deliver(p, t); p.attention = false; } }
            proto::ok(json!({"pane": id, "queue": p.queue, "delivered": op == "now"}))
        }
        "why" => {
            let id = target(srv, m, a)?;
            proto::ok(why(&m.panes[&id], id))
        }
        "agents" => {
            // Todos os agentes, de todos os workspaces (a janela filtra), com a fila e o "why".
            let mut out = Vec::new();
            for w in &m.workspaces {
                for (ti, t) in w.tabs.iter().enumerate() {
                    for id in t.all() {
                        let Some(p) = m.panes.get(&id) else { continue };
                        let Some(ag) = &p.agent else { continue };
                        let tab = if !t.title.is_empty() { t.title.split('|').next().unwrap_or("").trim().to_string() } else {
                            p.cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string()
                        };
                        out.push(json!({
                            "pane": id, "workspace": w.name, "tab": if tab.is_empty() { format!("aba {}", ti + 1) } else { tab }, "tab_index": ti + 1,
                            "profile": ag.config_dir.as_deref().map(profile_name).unwrap_or_else(|| "pessoal".into()),
                            "name": ag.name, "state": ag.state, "since": ag.since, "source": ag.source,
                            "step": ag.step, "msg": ag.msg, "prompt": ag.prompt,
                            "todo": ag.todo_done.zip(ag.todo_total), "tokens": ag.context_tokens, "session_tokens": ag.session_tokens,
                            "session": ag.session, "config_dir": ag.config_dir, "cwd": p.cwd,
                            "queue": p.queue, "attention": p.attention, "why": why(p, id)["lines"],
                        }));
                    }
                }
            }
            proto::ok(json!({"agents": out, "now": now_secs()}))
        }
        "record" => {
            let id = target(srv, m, a)?;
            let p = m.panes.get_mut(&id).unwrap();
            match p.rec.take() {
                Some((_, _, path)) => proto::ok(json!({"recording": false, "path": path})),
                None => {
                    let dir = proto::data_dir().join("recordings");
                    let _ = std::fs::create_dir_all(&dir);
                    let path = dir.join(format!("pane{id}-{}.cast", now_secs())).to_string_lossy().to_string();
                    let mut f = std::fs::File::create(&path).map_err(|e| e.to_string())?;
                    let head = json!({"version": 2, "width": p.cols, "height": p.rows, "timestamp": now_secs(), "title": p.title});
                    writeln!(f, "{head}").map_err(|e| e.to_string())?;
                    p.rec = Some((f, Instant::now(), path.clone()));
                    proto::ok(json!({"recording": true, "path": path}))
                }
            }
        }
        "jump" => {
            let id = target(srv, m, a)?;
            let p = m.panes.get_mut(&id).unwrap();
            p.resolve_marks();
            let mut vt = p.vt();
            let h = vt.term.history_size() as i64;
            let top = h - vt.term.grid().display_offset() as i64;
            let up = arg_str(a, "dir") != Some("down");
            let k = if up { p.marks.iter().rev().find(|k| k.prompt < top).cloned() } else { p.marks.iter().find(|k| k.prompt > top).cloned() };
            match k {
                Some(k) => {
                    let want = (h - k.prompt).clamp(0, h);
                    let cur = vt.term.grid().display_offset() as i64;
                    vt.term.scroll_display(Scroll::Delta((want - cur) as i32));
                    proto::ok(json!({"found": true}))
                }
                None => {
                    if !up { vt.term.scroll_display(Scroll::Bottom); }
                    proto::ok(json!({"found": false}))
                }
            }
        }
        "grep" => {
            let id = target(srv, m, a)?;
            let re = regex::RegexBuilder::new(arg_str(a, "regex").unwrap_or("")).case_insensitive(true).build().map_err(|e| e.to_string())?;
            let vt = m.panes[&id].vt();
            let mut hits = Vec::new();
            for l in (vt.term.topmost_line().0..=vt.term.bottommost_line().0).rev() {
                let t = line_text(&vt.term, l);
                if re.is_match(&t) { hits.push(json!({"line": l, "text": t})); if hits.len() >= 300 { break; } }
            }
            hits.reverse();
            proto::ok(json!({"hits": hits}))
        }
        "goto-line" => {
            let id = target(srv, m, a)?;
            let l = a.get("line").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let mut vt = m.panes[&id].vt();
            let screen = vt.term.screen_lines() as i32;
            let want = if l >= 0 { 0 } else { (-l + screen / 2).max(0) };
            let cur = vt.term.grid().display_offset() as i32;
            vt.term.scroll_display(Scroll::Delta(want - cur));
            proto::ok(json!({}))
        }
        "close" => {
            let id = target(srv, m, a)?;
            close_pane(m, id);
            proto::ok(json!({}))
        }
        "changes" => {
            // Arquivos mexidos na pasta do pane (o que o agente alterou no repo).
            let id = target(srv, m, a)?;
            let cwd = m.panes[&id].cwd.clone();
            let c = m.changes.get(&cwd).cloned().or_else(|| git_changes(&cwd)).unwrap_or_default();
            proto::ok(json!({"cwd": cwd, "files": c.files, "add": c.add, "del": c.del, "list": c.list}))
        }
        "reveal" => {
            // Mostra os segredos do pane por alguns segundos (a mascara volta sozinha).
            let id = target(srv, m, a)?;
            let secs = a.get("secs").and_then(|v| v.as_u64()).unwrap_or(30).min(600);
            m.panes.get_mut(&id).unwrap().reveal_until = Some(Instant::now() + Duration::from_secs(secs));
            proto::ok(json!({"secs": secs}))
        }
        "private" => {
            let id = target(srv, m, a)?;
            let p = m.panes.get_mut(&id).unwrap();
            p.private = a.get("on").and_then(|v| v.as_bool()).unwrap_or(!p.private);
            proto::ok(json!({"private": p.private}))
        }
        "focus" => {
            let id = match (arg_id(a, "pane"), arg_str(a, "dir")) {
                (Some(id), _) => id,
                (None, Some(dir)) => neighbor(srv, m, a, dir)?,
                _ => return Err("focus: pane ou dir".into()),
            };
            let (wi, ti) = locate(m, id).ok_or("pane sem aba")?;
            let w = &mut m.workspaces[wi];
            w.active = ti;
            let t = &mut w.tabs[ti];
            if t.floating == Some(id) { t.float_visible = true; }
            t.active = id;
            let name = w.name.clone();
            if let Some(c) = arg_str(a, "client") { view(m, c, &name); }
            if let Some(p) = m.panes.get_mut(&id) { p.attention = false; }
            proto::ok(json!({"pane": id}))
        }
        "tab" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let w = &mut m.workspaces[wi];
            let n = w.tabs.len() as i64;
            let idx = if let Some(d) = a.get("delta").and_then(|v| v.as_i64()) {
                (w.active as i64 + d).rem_euclid(n)
            } else {
                (a.get("index").and_then(|v| v.as_i64()).unwrap_or(1) - 1).clamp(0, n - 1)
            };
            w.active = idx as usize;
            proto::ok(json!({}))
        }
        "move-tab" => {
            // delta (relativo a aba ativa) | from/to (1-based, arrastar) | workspace (aba vira outra janela).
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let n = m.workspaces[wi].tabs.len() as i64;
            let from = a.get("from").and_then(|v| v.as_i64()).map(|f| (f - 1).clamp(0, n - 1) as usize).unwrap_or(m.workspaces[wi].active);
            if let Some(dest) = arg_str(a, "workspace") {
                let dest = clean(dest, 100);
                if n < 2 { return Err("a unica aba do workspace nao sai dele".into()); }
                let tab = m.workspaces[wi].tabs.remove(from);
                let w = &mut m.workspaces[wi];
                w.active = w.active.min(w.tabs.len() - 1);
                match m.workspaces.iter_mut().find(|w| w.name == dest) {
                    Some(w) => { w.tabs.push(tab); w.active = w.tabs.len() - 1; }
                    None => m.workspaces.push(Workspace { name: dest.clone(), tabs: vec![tab], active: 0 }),
                }
                return Ok(proto::ok(json!({"workspace": dest})));
            }
            let w = &mut m.workspaces[wi];
            let to = match a.get("to").and_then(|v| v.as_i64()) {
                Some(t) => (t - 1).clamp(0, n - 1) as usize,
                None => (from as i64 + a.get("delta").and_then(|v| v.as_i64()).unwrap_or(1)).clamp(0, n - 1) as usize,
            };
            // Fixadas ficam antes das soltas: o destino nao cruza a fronteira.
            let npin = w.tabs.iter().filter(|t| t.pinned).count();
            let to = if w.tabs[from].pinned { to.min(npin.saturating_sub(1)) } else { to.max(npin) };
            let t = w.tabs.remove(from);
            w.tabs.insert(to, t);
            w.active = to;
            proto::ok(json!({}))
        }
        "swap-panes" => {
            // Troca dois panes de lugar na mesma aba (pane + other, ou pane + dir).
            let id = target(srv, m, a)?;
            let other = match (arg_id(a, "other"), arg_str(a, "dir")) {
                (Some(o), _) => o,
                (None, Some(d)) => neighbor(srv, m, a, d)?,
                _ => return Err("swap-panes: other ou dir".into()),
            };
            if id == other { return Ok(proto::ok(json!({}))); }
            let (wi, ti) = locate(m, id).ok_or("pane sem aba")?;
            let t = &mut m.workspaces[wi].tabs[ti];
            if !t.root.contains(id) || !t.root.contains(other) { return Err("os dois panes precisam estar no layout da mesma aba".into()); }
            t.root.replace(id, Id::MAX);
            t.root.replace(other, id);
            t.root.replace(Id::MAX, other);
            t.active = id;
            proto::ok(json!({}))
        }
        "pip" => {
            // Liga/desliga o PiP do pane (o ativo por padrao).
            let id = target(srv, m, a)?;
            let on = a.get("on").and_then(|v| v.as_bool()).unwrap_or(m.pip != Some(id));
            m.pip = if on { Some(id) } else { None };
            proto::ok(json!({"pip": m.pip}))
        }
        "pin-tab" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let w = &mut m.workspaces[wi];
            let i = a.get("index").and_then(|v| v.as_i64()).map(|i| (i - 1).max(0) as usize).unwrap_or(w.active);
            if i >= w.tabs.len() { return Err("aba inexistente".into()); }
            let mut t = w.tabs.remove(i);
            t.pinned = a.get("on").and_then(|v| v.as_bool()).unwrap_or(!t.pinned);
            let pinned = t.pinned;
            // Vai para o fim do grupo das fixadas (ou para o comeco das soltas).
            let to = w.tabs.iter().filter(|t| t.pinned).count();
            w.tabs.insert(to, t);
            w.active = to;
            proto::ok(json!({"pinned": pinned}))
        }
        "tab-focus" => {
            // Aba pelo id, em qualquer workspace (alternar com a anterior).
            let id = arg_id(a, "id").ok_or("falta id")?;
            let (wi, ti) = m.workspaces.iter().enumerate()
                .find_map(|(wi, w)| w.tabs.iter().position(|t| t.id == id).map(|ti| (wi, ti))).ok_or("a aba nao existe mais")?;
            m.workspaces[wi].active = ti;
            let name = m.workspaces[wi].name.clone();
            if let Some(c) = arg_str(a, "client") { view(m, c, &name); }
            proto::ok(json!({}))
        }
        "next-blocked" => {
            // Proximo agente pedindo aprovacao, depois do pane informado (da a volta).
            let cur = arg_id(a, "after").unwrap_or(0);
            let mut ids: Vec<Id> = m.panes.iter().filter(|(_, p)| p.agent.as_ref().is_some_and(|a| a.state == "blocked")).map(|(id, _)| *id).collect();
            ids.sort();
            let id = *ids.iter().find(|i| **i > cur).or(ids.first()).ok_or("nenhum agente pedindo aprovacao")?;
            let (wi, ti) = locate(m, id).ok_or("pane sem aba")?;
            let w = &mut m.workspaces[wi];
            w.active = ti;
            w.tabs[ti].active = id;
            if w.tabs[ti].floating == Some(id) { w.tabs[ti].float_visible = true; }
            let name = w.name.clone();
            if let Some(c) = arg_str(a, "client") { view(m, c, &name); }
            if let Some(p) = m.panes.get_mut(&id) { p.attention = false; }
            proto::ok(json!({"pane": id, "total": ids.len()}))
        }
        "reopen-tab" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let (ws, t) = m.closed.pop().ok_or("nenhuma aba fechada para reabrir")?;
            let mut pending = Vec::new();
            let root = restore_node(srv, m, &t.root, &mut pending)?;
            let leaves = root.leaves();
            let mut tab = Tab::new(leaves[0], &t.title);
            tab.root = root;
            tab.color = t.color.clone();
            tab.pinned = t.pinned;
            // Volta para o workspace de onde saiu (se ainda existe), senao o atual.
            let wi = match m.workspaces.iter().position(|w| w.name == ws) { Some(i) => i, None => client_ws(m, srv, &client)? };
            let w = &mut m.workspaces[wi];
            let at = if tab.pinned { w.tabs.iter().filter(|t| t.pinned).count() } else { w.tabs.len() };
            w.tabs.insert(at, tab);
            w.active = at;
            let name = w.name.clone();
            view(m, &client, &name);
            let resumed = !pending.is_empty();
            send_later(srv, pending);
            proto::ok(json!({"resumed": resumed, "title": t.title}))
        }
        "close-tab" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let w = &m.workspaces[wi];
            let i = a.get("index").and_then(|v| v.as_i64()).map(|i| (i - 1).max(0) as usize).unwrap_or(w.active);
            let t = w.tabs.get(i).ok_or("aba inexistente")?;
            let ids = t.all();
            // A aba inteira (splits incluidos) para reabrir; o close_pane do
            // ultimo pane guardaria so ele.
            let full = SavedTab {
                title: t.title.clone(), zoomed: false, color: t.color.clone(), pinned: t.pinned,
                active: t.root.leaves().iter().position(|x| *x == t.active).unwrap_or(0), root: save_node(m, &t.root),
            };
            let ws = w.name.clone();
            let before = m.closed.len();
            for id in ids { close_pane(m, id); }
            m.closed.truncate(before);
            m.closed.push((ws, full));
            proto::ok(json!({"closed": i + 1}))
        }
        "archive-tab" => {
            // Arquiva a aba: grava em disco (pasta, comando, sessao do agente) e fecha os panes,
            // liberando memoria. "unarchive" reabre semanas depois, com o agente retomando a sessao.
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let w = &m.workspaces[wi];
            let i = a.get("index").and_then(|v| v.as_i64()).map(|i| (i - 1).max(0) as usize).unwrap_or(w.active);
            let t = w.tabs.get(i).ok_or("aba inexistente")?;
            let ids = t.all();
            let full = SavedTab {
                title: t.title.clone(), zoomed: false, color: t.color.clone(), pinned: t.pinned,
                active: t.root.leaves().iter().position(|x| *x == t.active).unwrap_or(0), root: save_node(m, &t.root),
            };
            let titulo = archive_title(&full);
            let ws = w.name.clone();
            let name = format!("{}-{}", now_secs(), titulo.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                .collect::<String>().split('-').filter(|x| !x.is_empty()).take(6).collect::<Vec<_>>().join("-"));
            std::fs::create_dir_all(archive_dir()).map_err(|e| e.to_string())?;
            let arq = ArchivedTab { ws, saved_at: now_secs(), tab: full };
            std::fs::write(archive_dir().join(format!("{name}.json")), serde_json::to_vec(&arq).unwrap()).map_err(|e| e.to_string())?;
            let before = m.closed.len();
            for id in ids { close_pane(m, id); }
            m.closed.truncate(before);
            proto::ok(json!({"name": name, "title": titulo}))
        }
        "archived" => {
            let mut v: Vec<Value> = std::fs::read_dir(archive_dir()).into_iter().flatten().flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .filter_map(|e| {
                    let arq: ArchivedTab = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
                    let leaves = saved_leaves(&arq.tab.root);
                    let agents: Vec<Value> = leaves.iter().filter_map(|l| match l {
                        Saved::Leaf { agent: Some(ag), cwd, .. } => Some(json!({"cwd": cwd, "name": ag.name, "session": ag.session,
                            "config_dir": ag.config_dir, "prompt": serde_json::to_value(ag).ok().and_then(|v| v["prompt"].as_str().map(String::from))})),
                        _ => None,
                    }).collect();
                    let cwd = leaves.iter().find_map(|l| match l { Saved::Leaf { cwd, .. } => Some(cwd.clone()), _ => None }).unwrap_or_default();
                    Some(json!({"name": e.path().file_stem()?.to_string_lossy(), "title": archive_title(&arq.tab), "workspace": arq.ws,
                        "saved_at": arq.saved_at, "cwd": cwd, "panes": leaves.len(), "agents": agents}))
                }).collect();
            v.sort_by(|a, b| b["saved_at"].as_u64().cmp(&a["saved_at"].as_u64()));
            proto::ok(json!({"archived": v}))
        }
        "unarchive" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let name = arg_str(a, "name").ok_or("falta name")?.to_string();
            let f = archive_dir().join(format!("{}.json", name.replace(['/', '\\'], "_")));
            let arq: ArchivedTab = serde_json::from_slice(&std::fs::read(&f).map_err(|_| format!("aba arquivada {name} nao existe"))?)
                .map_err(|e| e.to_string())?;
            let t = &arq.tab;
            let mut pending = Vec::new();
            let root = restore_node(srv, m, &t.root, &mut pending)?;
            let leaves = root.leaves();
            let mut tab = Tab::new(leaves[0], &t.title);
            tab.active = leaves[t.active.min(leaves.len() - 1)];
            tab.root = root;
            tab.color = t.color.clone();
            tab.pinned = t.pinned;
            // Volta para o workspace de onde saiu (se ainda existe), senao o atual.
            let wi = match m.workspaces.iter().position(|w| w.name == arq.ws) { Some(i) => i, None => client_ws(m, srv, &client)? };
            let w = &mut m.workspaces[wi];
            let at = if tab.pinned { w.tabs.iter().filter(|t| t.pinned).count() } else { w.tabs.len() };
            w.tabs.insert(at, tab);
            w.active = at;
            let ws = w.name.clone();
            view(m, &client, &ws);
            let resumed = !pending.is_empty();
            send_later(srv, pending);
            let _ = std::fs::remove_file(&f);
            proto::ok(json!({"resumed": resumed, "title": archive_title(&arq.tab), "workspace": ws}))
        }
        "delete-archived" => {
            let name = arg_str(a, "name").ok_or("falta name")?;
            std::fs::remove_file(archive_dir().join(format!("{}.json", name.replace(['/', '\\'], "_")))).map_err(|e| e.to_string())?;
            proto::ok(json!({}))
        }
        "block-output" => {
            let id = target(srv, m, a)?;
            m.panes.get_mut(&id).unwrap().resolve_marks();
            let p = &m.panes[&id];
            let abs = a.get("abs").and_then(|v| v.as_i64()).ok_or("falta abs")?;
            let k = p.marks.iter().find(|k| k.prompt == abs).ok_or("bloco nao encontrado")?;
            let vt = p.vt();
            let end = k.out_end.unwrap_or(vt.term.history_size() as i64 + vt.term.bottommost_line().0 as i64 + 1);
            let text = k.out_start.map(|s| abs_text(&vt.term, s, end)).unwrap_or_default();
            proto::ok(json!({"pane": id, "cmd": k.command, "text": text, "exit": k.exit, "ms": k.dur_ms}))
        }
        "search-all" => {
            // Todas as linhas que casam (para contador e marcas na barra de rolagem).
            let id = target(srv, m, a)?;
            let q = arg_str(a, "query").unwrap_or("");
            let pat = if q.len() > 2 && q.starts_with('/') && q.ends_with('/') { q[1..q.len() - 1].to_string() } else { regex::escape(q) };
            let re = regex::RegexBuilder::new(&pat).case_insensitive(true).build().map_err(|e| e.to_string())?;
            let vt = m.panes[&id].vt();
            let mut lines = Vec::new();
            if !q.is_empty() {
                for l in vt.term.topmost_line().0..=vt.term.bottommost_line().0 {
                    if re.is_match(&line_text(&vt.term, l)) { lines.push(l); if lines.len() >= 5000 { break; } }
                }
            }
            let history = vt.term.history_size() as i64;
            proto::ok(json!({"lines": lines, "history": history, "total": history + vt.term.screen_lines() as i64}))
        }
        "rename-tab" | "tab-color" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let w = &mut m.workspaces[wi];
            let t = w.active;
            if cmd == "rename-tab" { w.tabs[t].title = clean(arg_str(a, "title").unwrap_or(""), 100); }
            else { w.tabs[t].color = arg_str(a, "color").unwrap_or("").into(); }
            proto::ok(json!({}))
        }
        "rename-workspace" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let new = clean(arg_str(a, "name").ok_or("falta name")?, 100);
            let old = std::mem::replace(&mut m.workspaces[wi].name, new.clone());
            for c in m.clients.values_mut() { if c.workspace == old { c.workspace = new.clone(); } }
            proto::ok(json!({}))
        }
        "workspace" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let name = clean(arg_str(a, "name").ok_or("falta name")?, 100);
            if let Some(cwd) = arg_str(a, "cwd") {
                if !m.workspaces.iter().any(|w| w.name == name) {
                    let id = spawn_pane(srv, m, SpawnOpts { cwd: Some(cwd.into()), ..SpawnOpts::shell() })?;
                    m.workspaces.push(Workspace { name: name.clone(), tabs: vec![Tab::new(id, "")], active: 0 });
                }
            }
            ensure_workspace(m, srv, &name)?;
            view(m, &client, &name);
            proto::ok(json!({}))
        }
        "open-layout" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let spec = a.get("spec").ok_or("falta spec")?;
            let name = open_layout(srv, m, spec)?;
            view(m, &client, &name);
            proto::ok(json!({"workspace": name}))
        }
        "zoom" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let w = &mut m.workspaces[wi];
            let t = w.active;
            w.tabs[t].zoomed = !w.tabs[t].zoomed;
            proto::ok(json!({}))
        }
        "float" => {
            // Pane flutuante: liga/desliga e continua rodando escondido.
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let ti = m.workspaces[wi].active;
            // Popup: troca o flutuante atual por um novo rodando o comando.
            if a.get("replace").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(f) = m.workspaces[wi].tabs[ti].floating { close_pane(m, f); }
            }
            let wi = client_ws(m, srv, &client)?;
            let ti = m.workspaces[wi].active;
            match m.workspaces[wi].tabs[ti].floating {
                Some(f) => {
                    let t = &mut m.workspaces[wi].tabs[ti];
                    t.float_visible = !t.float_visible;
                    if t.float_visible { t.float_prev = t.active; t.active = f; }
                    else if t.active == f { t.active = if t.root.contains(t.float_prev) { t.float_prev } else { t.root.leaves()[0] }; }
                    proto::ok(json!({"pane": f, "visible": t.float_visible}))
                }
                None => {
                    let src_cwd = m.panes.get(&m.workspaces[wi].tabs[ti].active).map(|p| p.cwd.clone()).filter(|c| !c.is_empty());
                    let o = SpawnOpts {
                        cwd: arg_str(a, "cwd").map(String::from).or(src_cwd),
                        cmd: a.get("argv").and_then(parse_argv),
                        domain: arg_str(a, "domain").filter(|d| !d.is_empty()).map(String::from),
                        text: None, parent: caller.0,
                    };
                    let id = spawn_pane(srv, m, o)?;
                    let t = &mut m.workspaces[wi].tabs[ti];
                    t.floating = Some(id);
                    t.float_visible = true;
                    t.float_prev = t.active;
                    t.active = id;
                    proto::ok(json!({"pane": id, "visible": true}))
                }
            }
        }
        "adjust" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let dir = arg_str(a, "dir").unwrap_or("right");
            let n = a.get("amount").and_then(|v| v.as_i64()).unwrap_or(2) as i32;
            let (vertical, delta) = match dir { "left" => (true, -n), "right" => (true, n), "up" => (false, -n), _ => (false, n) };
            let area = Rect { x: 0, y: 0, w: m.size.0, h: m.size.1 };
            let w = &mut m.workspaces[wi];
            let t = w.active;
            let tab = &mut w.tabs[t];
            // Arrastar o divisor com o mouse manda o pane do lado.
            let active = arg_id(a, "pane").filter(|id| tab.root.contains(*id)).unwrap_or(tab.active);
            proto::ok(json!({"moved": tab.root.adjust(area, active, vertical, delta)}))
        }
        "scroll" => {
            let id = target(srv, m, a)?;
            let p = m.panes.get_mut(&id).unwrap();
            let s = match arg_str(a, "to") {
                Some("bottom") => Scroll::Bottom,
                Some("top") => Scroll::Top,
                Some("page_up") => Scroll::PageUp,
                Some("page_down") => Scroll::PageDown,
                _ => Scroll::Delta(a.get("delta").and_then(|v| v.as_i64()).unwrap_or(0) as i32),
            };
            let mut vt = p.vt();
            vt.term.scroll_display(s);
            proto::ok(json!({"offset": vt.term.grid().display_offset()}))
        }
        "search" => {
            let id = target(srv, m, a)?;
            let q = arg_str(a, "query").unwrap_or("");
            if q.is_empty() { return Ok(proto::ok(json!({"found": false}))); }
            // "/regex/" busca por regex; senao texto simples sem caixa.
            let pat = if q.len() > 2 && q.starts_with('/') && q.ends_with('/') { q[1..q.len() - 1].to_string() } else { regex::escape(q) };
            let re = regex::RegexBuilder::new(&pat).case_insensitive(true).build().map_err(|e| e.to_string())?;
            let mut vt = m.panes[&id].vt();
            let offset = vt.term.grid().display_offset() as i32;
            let start = a.get("from").and_then(|v| v.as_i64()).map(|v| v as i32).unwrap_or(-offset + vt.term.screen_lines() as i32 - 1);
            let top = vt.term.topmost_line().0;
            let mut found = None;
            let mut l = start;
            while l >= top {
                if re.is_match(&line_text(&vt.term, l)) { found = Some(l); break; }
                l -= 1;
            }
            match found {
                Some(l) => {
                    let screen = vt.term.screen_lines() as i32;
                    let want = if l >= 0 && l < screen { 0 } else { (-l + screen / 2).max(0) };
                    let cur = vt.term.grid().display_offset() as i32;
                    vt.term.scroll_display(Scroll::Delta(want - cur));
                    proto::ok(json!({"found": true, "line": l}))
                }
                None => proto::ok(json!({"found": false})),
            }
        }
        "set-state" => {
            let id = arg_id(a, "pane").or(caller.0).ok_or("falta pane")?;
            let state = arg_str(a, "state").ok_or("falta state")?;
            set_state(m, id, state, arg_str(a, "agent"), arg_str(a, "source").unwrap_or("hook"));
            if let Some(p) = m.panes.get_mut(&id) {
                if let Some(ag) = p.agent.as_mut() {
                    if let Some(s) = arg_str(a, "session") { ag.session = Some(clean(s, 100)); }
                    if let Some(d) = arg_str(a, "config_dir") { ag.config_dir = Some(d.into()).filter(|d: &String| !d.is_empty()); }
                    if let Some(t) = a.get("context_tokens").and_then(|v| v.as_u64()) { ag.context_tokens = Some(t); }
                    if let Some(t) = a.get("session_tokens").and_then(|v| v.as_u64()) { ag.session_tokens = Some(t); }
                    if let (Some(d), Some(t)) = (a.get("todo_done").and_then(|v| v.as_u64()), a.get("todo_total").and_then(|v| v.as_u64())) {
                        ag.todo_done = Some(d as u32);
                        ag.todo_total = Some(t as u32);
                    }
                    if let Some(t) = arg_str(a, "prompt").map(|t| clean(&t.replace(['\n', '\r'], " "), 400)).filter(|t| !t.trim().is_empty()) { ag.prompt = Some(t); }
                    if let Some(t) = a.get("step") { ag.step = t.as_str().map(|t| clean(t, 200)).filter(|t| !t.is_empty()); }
                    if let Some(e) = arg_str(a, "event") { ag.event = Some(clean(e, 40)); }
                    if let Some(t) = arg_str(a, "msg").map(|t| clean(&t.replace(['\n', '\r'], " "), 200)).filter(|t| !t.trim().is_empty()) { ag.msg = Some(t); }
                }
                if let Some(c) = arg_str(a, "cwd") { if !c.is_empty() { p.cwd = clean(c, 1024); } }
                // Agente no WSL aberto com `wsl` num pane do Windows: o pane passa a
                // ser do dominio da distro (a restauracao abre o WSL, nao o pwsh).
                if p.domain.is_empty() {
                    if let Some(d) = arg_str(a, "distro").and_then(|d| wsl_domain(&m.cfg.domains, d)) { p.domain = d; }
                }
            }
            flush_turn(m, id);
            // Orcamento de tokens: avisa uma vez quando a soma passa do limite.
            let total: u64 = m.panes.values().filter_map(|p| p.agent.as_ref()?.session_tokens).sum();
            if m.cfg.token_budget > 0 && total > m.cfg.token_budget && !m.budget_warned {
                m.budget_warned = true;
                emit(m, "budget", id);
                if let Some(e) = m.events.last_mut() { e.1["tokens"] = json!(total); }
            }
            proto::ok(json!({}))
        }
        "clear-attention" => {
            let id = target(srv, m, a)?;
            m.panes.get_mut(&id).unwrap().attention = false;
            proto::ok(json!({}))
        }
        "gui-action" => {
            // Dispara uma acao da janela (paleta, home, tema...). So o dono:
            // um pane nao comanda a GUI.
            if caller.0.is_some() { return Err("gui-action: so fora dos panes".into()); }
            m.event_seq += 1;
            let seq = m.event_seq;
            m.events.push((seq, json!({"event": "gui-action", "name": arg_str(a, "name").unwrap_or(""), "args": a.get("args").cloned().unwrap_or(json!([]))})));
            if m.events.len() > 64 { m.events.remove(0); }
            proto::ok(json!({}))
        }
        // Loop com verificador no pane do agente.
        "loop-start" => {
            let id = target(srv, m, a)?;
            let check = arg_str(a, "check").map(str::trim).filter(|c| !c.is_empty()).ok_or("falta check (o comando que verifica, ex.: cargo test)")?.to_string();
            let max = a.get("max").and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(5).clamp(1, 50) as u32;
            let task = arg_str(a, "task").unwrap_or("").trim().to_string();
            let p = m.panes.get_mut(&id).ok_or("pane nao existe")?;
            if p.agent.is_none() { return Err("o pane nao tem agente".into()); }
            let now = now_secs();
            // Sem tarefa: verifica ja (o agente esta parado; se nao estiver, espera ele parar).
            let mut l = LoopRun { pane: id, check: check.clone(), max, iter: 0, phase: "agent".into(), sent_at: 0, started: now, last_exit: None, last_out: String::new() };
            if !task.is_empty() {
                let msg = format!("{task}\n\n[Loop do Duck] Quando você parar, o Duck roda `{check}`; se falhar, a saída volta para você (até {max} voltas). Rode a verificação antes de parar.");
                queue_or_deliver(p, msg);
                l.sent_at = now;
            }
            m.loops.insert(id, l);
            srv.notify();
            proto::ok(json!({"pane": id, "max": max}))
        }
        "loop-stop" => {
            let id = target(srv, m, a)?;
            let Some(mut l) = m.loops.remove(&id) else { return Err("sem loop neste pane".into()) };
            if l.active() { l.phase = "stopped".into(); loop_finished(m, &l); }
            srv.notify();
            proto::ok(json!({}))
        }
        "loops" => {
            let list: Vec<&LoopRun> = m.loops.values().collect();
            proto::ok(json!({"loops": list}))
        }
        // Central de avisos: lista (mais novo primeiro), marcar como lidos, limpar.
        "inbox" => {
            let items: Vec<Value> = m.inbox.items.iter().rev().cloned().collect();
            proto::ok(json!({"items": items, "read": m.inbox.read}))
        }
        "inbox-read" => {
            m.inbox.read = m.inbox.seq;
            srv.notify();
            proto::ok(json!({}))
        }
        "inbox-clear" => {
            m.inbox.items.clear();
            m.inbox.read = m.inbox.seq;
            srv.notify();
            proto::ok(json!({}))
        }
        "events" => {
            let since = a.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
            let ev: Vec<Value> = m.events.iter().filter(|(s, _)| *s > since).map(|(s, e)| {
                let mut e = e.clone(); e["seq"] = json!(s); e
            }).collect();
            proto::ok(json!({"events": ev}))
        }
        "save" => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let names: Vec<String> = match arg_str(a, "workspace") {
                Some("*") => m.workspaces.iter().map(|w| w.name.clone()).collect(),
                Some(n) => vec![n.to_string()],
                None => { let wi = client_ws(m, srv, &client)?; vec![m.workspaces[wi].name.clone()] }
            };
            for n in &names { save_workspace(m, n)?; }
            proto::ok(json!({"saved": names}))
        }
        "states" => {
            let mut v: Vec<(u64, String)> = std::fs::read_dir(proto::state_dir()).map_err(|e| e.to_string())?
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json") && e.file_name() != "checkpoint.json")
                .map(|e| (e.metadata().and_then(|m| m.modified()).ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0),
                    e.path().file_stem().unwrap().to_string_lossy().to_string()))
                .collect();
            v.sort_by(|a, b| b.0.cmp(&a.0));
            proto::ok(json!({"states": v.iter().map(|(t, n)| json!({"name": n, "saved_at": t})).collect::<Vec<_>>()}))
        }
        "restore" => {
            let name = arg_str(a, "name").ok_or("falta name")?.to_string();
            let ws = restore_workspace(srv, m, &name)?;
            if let Some(c) = arg_str(a, "client") { view(m, c, &ws); }
            proto::ok(json!({"workspace": ws}))
        }
        "delete-state" => {
            let name = arg_str(a, "name").ok_or("falta name")?;
            std::fs::remove_file(state_file(name)).map_err(|e| e.to_string())?;
            proto::ok(json!({}))
        }
        "checkpoint" => {
            let (names, agents) = checkpoint(m)?;
            proto::ok(json!({"workspaces": names, "agents": agents}))
        }
        "checkpoint-restore" => {
            m.resurrect = false;
            let file = if a["previous"] == true { "checkpoint-anterior.json" } else { "checkpoint.json" };
            let cp: Value = serde_json::from_slice(&std::fs::read(proto::state_dir().join(file))
                .map_err(|_| "nenhum checkpoint salvo")?).map_err(|e| e.to_string())?;
            let mut restored = Vec::new();
            for n in cp["workspaces"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                // Ja aberto com conteudo (server nao reiniciou): nao duplica.
                let open = m.workspaces.iter().any(|w| w.name == n && (w.tabs.len() > 1 || w.tabs.iter().any(|t| t.root.leaves().len() > 1)));
                if open { continue; }
                // Workspace "vazio" criado pela GUI ao abrir: substitui.
                if let Some(i) = m.workspaces.iter().position(|w| w.name == n) {
                    let ids: Vec<Id> = m.workspaces[i].tabs.iter().flat_map(|t| t.all()).collect();
                    for id in ids { close_pane(m, id); }
                }
                restored.push(restore_workspace(srv, m, n)?);
            }
            if let (Some(c), Some(first)) = (arg_str(a, "client"), restored.first()) { view(m, c, first); }
            proto::ok(json!({"restored": restored}))
        }
        "resurrect-dismiss" => { m.resurrect = false; proto::ok(json!({})) }
        "reload" => {
            m.cfg = config::load_config().0;
            m.secrets = m.cfg.secret_patterns.iter().filter_map(|r| regex::Regex::new(r).ok()).collect();
            proto::ok(json!({}))
        }
        "restart-server" => {
            // Atualizar o Duck sem perder nada: grava o layout e sai; os shells
            // ficam nos ptyhosts e o proximo server (a janela sobe um) reconecta.
            if caller.0.is_some() { return Err("restart-server: so fora dos panes".into()); }
            let snap = serde_json::to_string(&live_snapshot(m)).map_err(|e| e.to_string())?;
            std::fs::write(proto::data_dir().join("live.json"), snap).map_err(|e| e.to_string())?;
            std::thread::spawn(|| { std::thread::sleep(Duration::from_millis(300)); std::process::exit(0); });
            proto::ok(json!({"restarting": true}))
        }
        // Extensoes (src/ext.rs): so o dono; um pane nao fala com elas.
        "ext-send" | "ext-restart" => {
            if caller.0.is_some() { return Err(format!("{cmd}: so fora dos panes")); }
            let ext = arg_str(a, "ext").unwrap_or("");
            if cmd == "ext-restart" {
                m.ext.restart(Some(ext).filter(|e| !e.is_empty()), &ext_sink(srv));
            } else {
                let msg = a.get("msg").cloned().ok_or("falta msg")?;
                match arg_str(a, "perm") { Some(p) => m.ext.send_perm(ext, p, msg), None => m.ext.send(ext, msg) }
            }
            proto::ok(json!({}))
        }
        "kill-server" => {
            for p in m.panes.values() { let _ = p.io.send(Io::Kill); }
            let _ = std::fs::remove_file(proto::data_dir().join("live.json"));
            std::thread::sleep(Duration::from_millis(300));
            std::process::exit(0);
        }
        other => return Err(format!("comando desconhecido: {other}")),
    };
    Ok(r)
}

fn split_cmd(s: &str) -> Vec<String> {
    // Aspas simples/duplas agrupam; o resto separa por espaco.
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q: Option<char> = None;
    for c in s.chars() {
        match (q, c) {
            (None, '"' | '\'') => q = Some(c),
            (Some(x), c) if c == x => q = None,
            (None, ' ') => if !cur.is_empty() { out.push(std::mem::take(&mut cur)); },
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() { out.push(cur); }
    out
}

fn spawn_into(srv: &Arc<Server>, m: &mut Mux, a: &Value, wh: &str, o: SpawnOpts, focus: bool) -> Result<Id, String> {
    match wh {
        "right" | "down" | "left" | "up" => {
            let t = target(srv, m, a)?;
            let (wi, ti) = locate(m, t).ok_or("pane sem aba")?;
            // Flutuante nao divide: o split vai para o pane debaixo dele.
            let t = { let tab = &m.workspaces[wi].tabs[ti]; if tab.floating == Some(t) { tab.float_prev } else { t } };
            // Herda o cwd e o dominio do pane de origem, como o split do WezTerm.
            let src = &m.panes[&t];
            let o = SpawnOpts {
                cwd: o.cwd.or_else(|| Some(src.cwd.clone()).filter(|c| !c.is_empty())),
                domain: o.domain.or_else(|| Some(src.domain.clone()).filter(|d| !d.is_empty())),
                ..o
            };
            let new = spawn_pane(srv, m, o)?;
            let tab = &mut m.workspaces[wi].tabs[ti];
            tab.zoomed = false;
            tab.float_visible = false;
            tab.root.split_leaf(t, new, wh == "right" || wh == "left");
            if wh == "left" || wh == "up" {
                fn swap(n: &mut Node, new: Id) {
                    if let Node::Split { a, b, .. } = n {
                        if matches!(**b, Node::Leaf(x) if x == new) { std::mem::swap(a, b); return; }
                        swap(a, new); swap(b, new);
                    }
                }
                swap(&mut tab.root, new);
            }
            if focus { tab.active = new; }
            Ok(new)
        }
        _ => {
            let title = clean(arg_str(a, "title").unwrap_or(""), 100);
            let wi = if let Some(ws) = arg_str(a, "workspace") {
                match m.workspaces.iter().position(|w| w.name == ws) {
                    Some(i) => i,
                    None => {
                        // Workspace novo nasce ja com este pane (sem aba extra).
                        let new = spawn_pane(srv, m, o)?;
                        m.workspaces.push(Workspace { name: clean(ws, 100), tabs: vec![Tab::new(new, &title)], active: 0 });
                        return Ok(new);
                    }
                }
            } else if let Some(p) = arg_id(a, "pane") {
                locate(m, p).ok_or("pane sem aba")?.0
            } else {
                client_ws(m, srv, arg_str(a, "client").unwrap_or("cli"))?
            };
            let new = spawn_pane(srv, m, o)?;
            let w = &mut m.workspaces[wi];
            w.tabs.push(Tab::new(new, &title));
            if focus { w.active = w.tabs.len() - 1; }
            Ok(new)
        }
    }
}

/// Layout declarativo (config `layouts`): {name, cwd, tabs=[{title, color,
/// layout = {cmd, cwd, domain} | {split='right'|'down', ratio, a, b}}]}.
fn open_layout(srv: &Arc<Server>, m: &mut Mux, spec: &Value) -> Result<String, String> {
    let base = spec["name"].as_str().unwrap_or("layout").to_string();
    let mut name = base.clone();
    let mut i = 2;
    while m.workspaces.iter().any(|w| w.name == name) { name = format!("{base} {i}"); i += 1; }
    let cwd = spec["cwd"].as_str().map(String::from);
    fn build(srv: &Arc<Server>, m: &mut Mux, n: &Value, cwd: &Option<String>) -> Result<Node, String> {
        if let Some(dir) = n["split"].as_str() {
            let a = build(srv, m, &n["a"], cwd)?;
            let b = build(srv, m, &n["b"], cwd)?;
            return Ok(Node::Split { vertical: dir != "down", ratio: n["ratio"].as_f64().unwrap_or(0.5) as f32, a: Box::new(a), b: Box::new(b) });
        }
        let id = spawn_pane(srv, m, SpawnOpts {
            cwd: n["cwd"].as_str().map(String::from).or_else(|| cwd.clone()),
            cmd: parse_argv(&n["cmd"]),
            domain: n["domain"].as_str().filter(|d| !d.is_empty()).map(String::from), text: None, parent: None,
        })?;
        Ok(Node::Leaf(id))
    }
    let mut tabs = Vec::new();
    for t in spec["tabs"].as_array().ok_or("layout sem tabs")? {
        let root = build(srv, m, &t["layout"], &cwd)?;
        let first = root.leaves()[0];
        let mut tab = Tab::new(first, t["title"].as_str().unwrap_or(""));
        tab.root = root;
        tab.color = t["color"].as_str().unwrap_or("").into();
        tabs.push(tab);
    }
    if tabs.is_empty() { return Err("layout sem abas".into()); }
    m.workspaces.push(Workspace { name: name.clone(), tabs, active: 0 });
    Ok(name)
}

fn neighbor(srv: &Arc<Server>, m: &mut Mux, a: &Value, dir: &str) -> Result<Id, String> {
    // A partir do pane informado (na aba dele) ou do ativo da janela.
    let (wi, ti, from) = match arg_id(a, "pane").and_then(|p| locate(m, p).map(|(w, t)| (w, t, p))) {
        Some(x) => x,
        None => {
            let client = arg_str(a, "client").unwrap_or("cli").to_string();
            let wi = client_ws(m, srv, &client)?;
            let ti = m.workspaces[wi].active;
            (wi, ti, m.workspaces[wi].tabs[ti].active)
        }
    };
    let t = &m.workspaces[wi].tabs[ti];
    let mut rects = Vec::new();
    t.root.layout(Rect { x: 0, y: 0, w: m.size.0, h: m.size.1 }, &mut rects);
    let Some(cur) = rects.iter().find(|(id, _)| *id == from).map(|x| x.1) else { return Ok(from) };
    let (cx, cy) = (cur.x as i32 * 2 + cur.w as i32, cur.y as i32 * 2 + cur.h as i32);
    let best = rects.iter().filter(|(id, r)| *id != from && match dir {
        "left" => r.x + r.w <= cur.x,
        "right" => r.x >= cur.x + cur.w,
        "up" => r.y + r.h <= cur.y,
        _ => r.y >= cur.y + cur.h,
    }).min_by_key(|(_, r)| {
        let (x, y) = (r.x as i32 * 2 + r.w as i32, r.y as i32 * 2 + r.h as i32);
        (x - cx).abs() + (y - cy).abs()
    });
    Ok(best.map(|b| b.0).unwrap_or(from))
}

fn wait(srv: &Arc<Server>, a: &Value) -> Result<Value, String> {
    let id = arg_id(a, "pane").ok_or("falta pane")?;
    let want: Vec<String> = arg_str(a, "state").unwrap_or("blocked,done,idle").split(',').map(String::from).collect();
    let timeout = Duration::from_secs_f64(a.get("timeout").and_then(|v| v.as_f64()).unwrap_or(600.0));
    let start = Instant::now();
    let t0 = now_secs();
    loop {
        {
            let m = srv.lock();
            let Some(p) = m.panes.get(&id) else { return Ok(proto::ok(json!({"state": "closed"}))) };
            let st = p.agent.as_ref().map(|a| a.state.clone()).unwrap_or_default();
            if want.contains(&st) { return Ok(proto::ok(json!({"state": st}))); }
            // Terminou e ja foi visto (virou idle) entre duas olhadas: vale como done.
            if want.iter().any(|w| w == "done") && p.agent.as_ref().and_then(|a| a.done_at).is_some_and(|d| d >= t0) {
                return Ok(proto::ok(json!({"state": "done"})));
            }
        }
        if start.elapsed() > timeout { return Err("timeout".into()); }
        let g = srv.gen.lock().unwrap_or_else(|e| e.into_inner());
        let _ = srv.cv.wait_timeout(g, Duration::from_secs(2));
    }
}

// ------------------------------------------------------------------ persistencia

#[derive(Serialize, Deserialize)]
enum Saved {
    Leaf { cwd: String, domain: String, cmd: Vec<String>, text: String, agent: Option<Agent> },
    Split { vertical: bool, ratio: f32, a: Box<Saved>, b: Box<Saved> },
}

#[derive(Serialize, Deserialize)]
struct SavedTab { title: String, zoomed: bool, active: usize, root: Saved, #[serde(default)] color: String, #[serde(default)] pinned: bool }

#[derive(Serialize, Deserialize)]
struct SavedWs { name: String, saved_at: u64, active: usize, tabs: Vec<SavedTab> }

/// Aba arquivada: fica em disco (state/arquivo/<nome>.json) com os panes fechados.
#[derive(Serialize, Deserialize)]
struct ArchivedTab { ws: String, saved_at: u64, tab: SavedTab }

fn archive_dir() -> std::path::PathBuf { proto::state_dir().join("arquivo") }

fn saved_leaves(s: &Saved) -> Vec<&Saved> {
    match s {
        Saved::Leaf { .. } => vec![s],
        Saved::Split { a, b, .. } => { let mut v = saved_leaves(a); v.extend(saved_leaves(b)); v }
    }
}

/// Nome para mostrar: o fixo da aba, senao o ultimo pedido ao agente, senao a pasta.
fn archive_title(t: &SavedTab) -> String {
    if !t.title.trim().is_empty() { return t.title.trim().to_string(); }
    let leaves = saved_leaves(&t.root);
    let prompt = leaves.iter().find_map(|l| match l {
        Saved::Leaf { agent: Some(ag), .. } => serde_json::to_value(ag).ok().and_then(|v| v["prompt"].as_str().map(String::from)),
        _ => None,
    });
    if let Some(p) = prompt.filter(|p| !p.trim().is_empty()) { return p.chars().take(60).collect(); }
    leaves.iter().find_map(|l| match l {
        Saved::Leaf { cwd, .. } => std::path::Path::new(cwd).file_name().map(|f| f.to_string_lossy().to_string()),
        _ => None,
    }).unwrap_or_else(|| "aba".into())
}

fn state_file(name: &str) -> std::path::PathBuf {
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || "-_ .".contains(c) { c } else { '_' }).collect();
    proto::state_dir().join(format!("{safe}.json"))
}

fn save_node(m: &Mux, n: &Node) -> Saved {
    match n {
        Node::Leaf(id) => {
            let p = &m.panes[id];
            Saved::Leaf {
                cwd: p.cwd.clone(), domain: p.domain.clone(), cmd: p.cmd.clone(),
                // Privado nao vai para o disco; o resto passa pelo filtro de segredos.
                text: if p.private { String::new() } else { scrub(m, pane_text(&p.vt().term, Some(200))) },
                // Sem sessao tambem: na restauracao o pane explica por que
                // nao retomou (hooks do Duck faltando no perfil do Claude).
                agent: p.agent.clone(),
            }
        }
        Node::Split { vertical, ratio, a, b } => Saved::Split {
            vertical: *vertical, ratio: *ratio, a: Box::new(save_node(m, a)), b: Box::new(save_node(m, b)),
        },
    }
}

fn save_workspace(m: &Mux, name: &str) -> Result<(), String> {
    let w = m.workspaces.iter().find(|w| w.name == name).ok_or(format!("workspace {name} nao existe"))?;
    let s = SavedWs {
        name: name.into(), saved_at: now_secs(), active: w.active,
        tabs: w.tabs.iter().map(|t| SavedTab {
            title: t.title.clone(), zoomed: t.zoomed, color: t.color.clone(), pinned: t.pinned,
            active: t.root.leaves().iter().position(|x| *x == t.active).unwrap_or(0),
            root: save_node(m, &t.root),
        }).collect(),
    };
    std::fs::write(state_file(name), serde_json::to_vec(&s).unwrap()).map_err(|e| e.to_string())
}

fn checkpoint(m: &Mux) -> Result<(Vec<String>, usize), String> {
    let names: Vec<String> = m.workspaces.iter().map(|w| w.name.clone()).collect();
    for n in &names { save_workspace(m, n)?; }
    let agents: Vec<Value> = m.panes.values().filter_map(|p| p.agent.as_ref().filter(|a| a.session.is_some())
        .map(|a| json!({"cwd": p.cwd, "domain": p.domain, "session": a.session, "agent": a.name, "config_dir": a.config_dir}))).collect();
    let n = agents.len();
    let cp = json!({"saved_at": now_secs(), "workspaces": names, "agents": agents});
    std::fs::write(proto::state_dir().join("checkpoint.json"), serde_json::to_vec_pretty(&cp).unwrap()).map_err(|e| e.to_string())?;
    Ok((names, n))
}

/// Dominio do Duck que abre a distro do WSL (`wsl.exe -d <distro>`).
fn wsl_domain(domains: &[config::Domain], distro: &str) -> Option<String> {
    domains.iter().find(|d| d.cmd.first().is_some_and(|c| c.to_lowercase().contains("wsl"))
        && d.cmd.windows(2).any(|w| (w[0] == "-d" || w[0] == "--distribution") && w[1].eq_ignore_ascii_case(distro)))
        .map(|d| d.name.clone())
}

/// Comando que retoma a sessao do agente, no shell do pane (o shell fica
/// depois que o agente sai).
fn resume_line(domain_cmd: &[String], a: &Agent, extra: &str) -> Option<String> {
    let session = a.session.as_ref()?;
    // Os outros agentes (pelos hooks deles): cada um retoma de um jeito.
    match a.name.as_str() {
        "codex" => return Some(format!("codex resume {session}\r")),
        "gemini" => return Some(format!("gemini --resume {session}\r")),
        "kiro-cli" => return Some("kiro-cli chat --resume\r".into()),
        _ => {}
    }
    let bin = if a.name.is_empty() { "claude" } else { &a.name };
    // Opcoes da config (ex.: --dangerously-skip-permissions) voltam junto.
    let session = &if extra.trim().is_empty() { session.clone() } else { format!("{session} {}", extra.trim()) };
    // Fora do Windows (ou no WSL) o shell do pane e POSIX.
    let posix = !cfg!(windows) || domain_cmd.first().is_some_and(|c| c.to_lowercase().contains("wsl"));
    Some(match (&a.config_dir, posix) {
        (Some(d), true) => format!("CLAUDE_CONFIG_DIR='{d}' {bin} --resume {session}\r"),
        (Some(d), false) => format!("$env:CLAUDE_CONFIG_DIR='{d}'; {bin} --resume {session}\r"),
        (None, _) => format!("{bin} --resume {session}\r"),
    })
}

/// Perfis ja avisados na restauracao em andamento (um aviso por perfil,
/// nao um por pane; vale um minuto, o tempo de restaurar tudo).
static RESTORE_WARNED: Mutex<Option<(Instant, HashSet<String>)>> = Mutex::new(None);

/// Aviso escrito no pane quando o agente salvo nao tem sessao para retomar:
/// em geral os hooks do Duck nao estao no perfil do Claude (sem eles o Duck
/// nao fica sabendo o id da sessao), ou estao no formato antigo do Windows.
fn restore_warning(a: &Agent, domain_cmd: &[String]) -> String {
    let wsl = domain_cmd.first().is_some_and(|c| c.to_lowercase().contains("wsl"));
    // Perfil do pane: o que o hook informou; sem hook nao se sabe, entao
    // olha todos os ~/.claude* (no WSL o perfil e de la: so o comando).
    let profiles: Vec<std::path::PathBuf> = match &a.config_dir {
        Some(d) => vec![std::path::PathBuf::from(d)],
        None if wsl => vec![],
        None => crate::cli::claude_profiles(),
    };
    let bad: Vec<(std::path::PathBuf, crate::cli::HookState)> = profiles.iter().map(|d| d.join("settings.json"))
        .map(|f| { let st = crate::cli::hook_state(&f); (f, st) })
        .filter(|(_, st)| *st != crate::cli::HookState::Ok).collect();
    let mut warned = RESTORE_WARNED.lock().unwrap();
    if warned.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(60)) { *warned = Some((Instant::now(), HashSet::new())); }
    let seen = &mut warned.as_mut().unwrap().1;
    let y = |t: &str| format!("\x1b[33m{t}\x1b[0m\n");
    if bad.is_empty() {
        return y(&format!("Duck: a sessao do {} deste pane nao foi restaurada: ela nao chegou a ser registrada (o hook do Duck nao informou o id). Abra o agente e use /resume.",
            if a.name.is_empty() { "Claude" } else { &a.name }));
    }
    let mut out = String::new();
    for (f, st) in &bad {
        let key = f.to_string_lossy().to_string();
        if !seen.insert(key) { continue; }
        let why = match st {
            crate::cli::HookState::Legacy => format!("os hooks do Duck em {} estao no formato antigo, que o Claude no Windows nao roda sem o Git Bash.", f.display()),
            crate::cli::HookState::Invalid(e) => format!("o {} esta invalido ({e}).", f.display()),
            _ => format!("os hooks do Duck nao estao instalados em {}.", f.display()),
        };
        out.push_str(&y(&format!("Duck: nao foi possivel restaurar a sessao do Claude: {why}")));
        out.push_str(&y(&format!("Para instalar: {}", crate::cli::hooks_fix_cmd(f))));
    }
    if out.is_empty() { out = y("Duck: a sessao do Claude deste pane nao foi restaurada (hooks do Duck faltando no perfil: veja o aviso no primeiro pane ou rode duck doctor)."); }
    out
}

fn restore_node(srv: &Arc<Server>, m: &mut Mux, s: &Saved, pending: &mut Vec<(Id, String)>) -> Result<Node, String> {
    match s {
        Saved::Leaf { cwd, domain, cmd, text, agent } => {
            let id = spawn_pane(srv, m, SpawnOpts {
                cwd: Some(cwd.clone()).filter(|c| !c.is_empty()),
                cmd: Some(cmd.clone()).filter(|c| !c.is_empty()),
                domain: Some(domain.clone()).filter(|d| !d.is_empty() && m.cfg.domains.iter().any(|x| &x.name == d)),
                text: Some(text.clone()),
                parent: None,
            })?;
            if let Some(a) = agent {
                let dcmd = m.cfg.domains.iter().find(|d| &d.name == domain).map(|d| d.cmd.clone()).unwrap_or_default();
                match resume_line(&dcmd, a, &m.cfg.resume_args) {
                    Some(line) => pending.push((id, line)),
                    // Tinha agente, mas sem sessao para retomar: diz por que no pane.
                    None => if let Some(p) = m.panes.get_mut(&id) {
                        let msg = restore_warning(a, &dcmd);
                        p.advance(msg.replace('\n', "\r\n").as_bytes());
                    }
                }
            }
            Ok(Node::Leaf(id))
        }
        Saved::Split { vertical, ratio, a, b } => Ok(Node::Split {
            vertical: *vertical, ratio: *ratio,
            a: Box::new(restore_node(srv, m, a, pending)?),
            b: Box::new(restore_node(srv, m, b, pending)?),
        }),
    }
}

fn restore_workspace(srv: &Arc<Server>, m: &mut Mux, name: &str) -> Result<String, String> {
    let s: SavedWs = serde_json::from_slice(&std::fs::read(state_file(name)).map_err(|_| format!("estado {name} nao existe"))?)
        .map_err(|e| e.to_string())?;
    let mut ws_name = s.name.clone();
    let mut i = 2;
    while m.workspaces.iter().any(|w| w.name == ws_name) { ws_name = format!("{} {i}", s.name); i += 1; }
    let mut tabs = Vec::new();
    let mut pending = Vec::new();
    for t in &s.tabs {
        let root = restore_node(srv, m, &t.root, &mut pending)?;
        let leaves = root.leaves();
        let mut tab = Tab::new(leaves[0], &t.title);
        tab.active = leaves[t.active.min(leaves.len() - 1)];
        tab.root = root;
        tab.zoomed = t.zoomed;
        tab.color = t.color.clone();
        tab.pinned = t.pinned;
        tabs.push(tab);
    }
    let active = s.active.min(tabs.len().saturating_sub(1));
    m.workspaces.push(Workspace { name: ws_name.clone(), tabs, active });
    send_later(srv, pending);
    Ok(ws_name)
}

/// O shell precisa subir antes de receber o comando de retomada.
fn send_later(srv: &Arc<Server>, pending: Vec<(Id, String)>) {
    if pending.is_empty() { return; }
    let s2 = srv.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(2500));
        let m = s2.lock();
        for (id, line) in pending {
            if let Some(p) = m.panes.get(&id) { p.write(line.as_bytes()); }
        }
    });
}

/// `git status` + `git diff --numstat HEAD` da pasta: o que mudou no repo.
fn git_changes(cwd: &str) -> Option<Changes> {
    // So pasta do Windows (a do WSL comeca com /) e que exista.
    if cwd.is_empty() || cwd.starts_with('/') || !std::path::Path::new(cwd).is_dir() { return None; }
    let run = |args: &[&str]| -> Option<String> {
        let mut c = std::process::Command::new("git");
        c.arg("-C").arg(cwd).args(args);
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
        let o = c.output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
    };
    let status = run(&["status", "--porcelain=v1", "--untracked-files=all"])?;
    let mut nums: HashMap<String, (i64, i64)> = HashMap::new();
    for l in run(&["diff", "--numstat", "HEAD"]).unwrap_or_default().lines() {
        let f: Vec<&str> = l.splitn(3, '\t').collect();
        if f.len() == 3 { nums.insert(f[2].to_string(), (f[0].parse().unwrap_or(0), f[1].parse().unwrap_or(0))); }
    }
    let mut c = Changes::default();
    for l in status.lines() {
        if l.len() < 4 { continue; }
        let st = l[..2].trim().to_string();
        let path = l[3..].rsplit(" -> ").next().unwrap_or("").trim_matches('"').to_string();
        // Arquivo novo (fora do indice): o diff nao conta; conta as linhas dele.
        let (a, d) = nums.get(&path).copied().unwrap_or_else(|| {
            let f = std::path::Path::new(cwd).join(&path);
            let small = std::fs::metadata(&f).is_ok_and(|m| m.is_file() && m.len() < 1_000_000);
            (if st == "??" && small { std::fs::read(&f).map(|b| bytecount_lines(&b)).unwrap_or(0) } else { 0 }, 0)
        });
        c.add += a;
        c.del += d;
        c.list.push((if st.is_empty() { "M".into() } else { st }, path, a, d));
    }
    c.files = c.list.len();
    c.list.sort_by(|x, y| (y.2 + y.3).cmp(&(x.2 + x.3)));
    c.list.truncate(200);
    Some(c)
}

fn bytecount_lines(b: &[u8]) -> i64 {
    if b.is_empty() { return 0; }
    b.iter().filter(|c| **c == 10).count() as i64 + if b.last() == Some(&10) { 0 } else { 1 }
}

/// A cada 5s: arquivos mexidos nas pastas onde ha agente (git fora do lock).
fn changes_loop(srv: Arc<Server>) {
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let cwds: std::collections::BTreeSet<String> = srv.lock().panes.values().filter(|p| p.agent.is_some()).map(|p| p.cwd.clone()).collect();
        let mut fresh = HashMap::new();
        for c in cwds { if let Some(ch) = git_changes(&c) { fresh.insert(c, ch); } }
        let mut m = srv.lock();
        let changed = fresh.iter().any(|(k, v)| m.changes.get(k).is_none_or(|o| o.files != v.files || o.add != v.add || o.del != v.del)) || fresh.len() != m.changes.len();
        m.changes = fresh;
        drop(m);
        if changed { srv.notify(); }
    }
}

/// Autosave: estado de cada workspace + checkpoint (o que o server oferece
/// para restaurar depois de um reboot).
fn autosave_loop(srv: Arc<Server>) {
    loop {
        let mins = srv.lock().cfg.autosave_minutes;
        std::thread::sleep(Duration::from_secs(60 * mins.max(1)));
        if mins == 0 { continue; }
        let m = srv.lock();
        if m.workspaces.is_empty() { continue; }
        // Checkpoint de antes do reboot ainda oferecido: gravar agora trocaria
        // a sessao boa pela vazia que acabou de abrir.
        if m.resurrect { continue; }
        if let Err(e) = checkpoint(&m) { proto::log(&format!("autosave: {e}")); }
    }
}

// ------------------------------------------------------------------ live.json

#[derive(Serialize, Deserialize)]
struct LiveTab { title: String, root: Node, active: Id, zoomed: bool, floating: Option<Id>, color: String, #[serde(default)] pinned: bool }
#[derive(Serialize, Deserialize)]
struct LiveWs { name: String, active: usize, tabs: Vec<LiveTab> }
#[derive(Serialize, Deserialize)]
struct Live { workspaces: Vec<LiveWs>, panes: HashMap<Id, PaneMeta>, next: Id }

fn live_snapshot(m: &Mux) -> Live {
    Live {
        next: m.next,
        workspaces: m.workspaces.iter().map(|w| LiveWs {
            name: w.name.clone(), active: w.active,
            tabs: w.tabs.iter().map(|t| LiveTab {
                title: t.title.clone(), root: t.root.clone(), active: t.active, zoomed: t.zoomed,
                floating: t.floating, color: t.color.clone(), pinned: t.pinned,
            }).collect(),
        }).collect(),
        panes: m.panes.iter().map(|(id, p)| (*id, PaneMeta {
            title: p.title.clone(), cwd: p.cwd.clone(), domain: p.domain.clone(), cmd: p.cmd.clone(),
            agent: p.agent.clone(), token: p.token.clone(), parent: p.parent, private: p.private, size: (if p.cols == 0 { p.vt().term.columns() as u16 } else { p.cols }, p.rows),
        })).collect(),
    }
}

/// Grava o layout vivo quando muda (o server seguinte remonta as abas).
fn live_loop(srv: Arc<Server>) {
    let path = proto::data_dir().join("live.json");
    let mut last = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let snap = serde_json::to_string(&live_snapshot(&srv.lock())).unwrap_or_default();
        if snap != last {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, &snap).is_ok() { let _ = std::fs::rename(&tmp, &path); }
            last = snap;
        }
    }
}

/// Server novo: reconecta aos hosts vivos e remonta o layout de live.json.
fn recover(srv: &Arc<Server>) {
    let hosts = ptyhost::alive();
    let live: Option<Live> = std::fs::read(proto::data_dir().join("live.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let mut m = srv.lock();
    let (cols, rows) = m.size;
    let mut attached = Vec::new();
    for h in &hosts {
        let Ok(c) = ptyhost::connect(&h.pipe) else { proto::log(&format!("host {} vivo mas sem pipe", h.id)); continue };
        let meta = live.as_ref().and_then(|l| l.panes.get(&h.id).cloned()).unwrap_or_else(|| PaneMeta {
            cwd: h.cwd.clone(), token: proto::random_hex(16), ..Default::default()
        });
        let (c_, r_) = if meta.size.0 >= 2 && meta.size.1 >= 2 { meta.size } else { (cols, rows) };
        attach(srv, &mut m, h.id, c, Some(h.pid), meta, None, c_, r_);
        // Recuperado: o primeiro layout cutuca o tamanho (pane_json) para os
        // programas de tela cheia (Claude Code, vim) se redesenharem.
        if let Some(p) = m.panes.get_mut(&h.id) { p.cols = 0; }
        attached.push(h.id);
        m.next = m.next.max(h.id + 1);
    }
    if attached.is_empty() {
        // Nada vivo de verdade (reboot ou primeira vez): oferece o ultimo
        // checkpoint. Ate a pessoa responder, o autosave nao grava por cima.
        m.resurrect = proto::state_dir().join("checkpoint.json").exists();
        // Copia de antes do reboot: um "Agora nao" por engano nao perde a
        // sessao (Ctrl+Shift+P > "Restaurar a sessao de antes do reboot").
        if m.resurrect {
            let _ = std::fs::copy(proto::state_dir().join("checkpoint.json"), proto::state_dir().join("checkpoint-anterior.json"));
        }
        proto::log(&format!("nenhum shell vivo de antes{}", if m.resurrect { "; checkpoint oferecido" } else { "" }));
        return;
    }
    if let Some(l) = &live { m.next = m.next.max(l.next); }
    let mut placed: Vec<Id> = Vec::new();
    for lw in live.into_iter().flat_map(|l| l.workspaces) {
        let mut tabs = Vec::new();
        for lt in lw.tabs {
            let mut root = Some(lt.root);
            for id in root.as_ref().map(|r| r.leaves()).unwrap_or_default() {
                if !attached.contains(&id) { root = root.and_then(|r| r.remove(id)); }
            }
            let Some(root) = root else { continue };
            let leaves = root.leaves();
            placed.extend(&leaves);
            let mut tab = Tab::new(leaves[0], &lt.title);
            tab.active = if leaves.contains(&lt.active) { lt.active } else { leaves[0] };
            tab.root = root;
            tab.zoomed = lt.zoomed;
            tab.color = lt.color;
            tab.pinned = lt.pinned;
            if let Some(f) = lt.floating.filter(|f| attached.contains(f)) { tab.floating = Some(f); placed.push(f); }
            tabs.push(tab);
        }
        if !tabs.is_empty() {
            let active = lw.active.min(tabs.len() - 1);
            m.workspaces.push(Workspace { name: lw.name, tabs, active });
        }
    }
    let orphans: Vec<Id> = attached.iter().copied().filter(|id| !placed.contains(id)).collect();
    if !orphans.is_empty() {
        m.workspaces.push(Workspace { name: "recuperado".into(), tabs: orphans.iter().map(|id| Tab::new(*id, "")).collect(), active: 0 });
    }
    m.recovered = attached.len();
    proto::log(&format!("recuperados {} shells de um server anterior", attached.len()));
}

// ------------------------------------------------------------------ conexoes

fn serve_conn(srv: Arc<Server>, conn: Stream, token: String) {
    if !proto::peer_is_me(&conn) { proto::log("conexao recusada: outro usuario"); return; }
    let mut reader = BufReader::new(conn);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() { return; }
    let presented = line.trim().to_string();
    // Token do dono (GUI, CLI fora do Duck) ou de um pane (escopo do pane).
    let caller = if presented == token {
        Caller(None)
    } else {
        match srv.lock().panes.iter().find(|(_, p)| !p.token.is_empty() && p.token == presented).map(|(id, _)| *id) {
            Some(id) => Caller(Some(id)),
            None => return,
        }
    };
    loop {
        line.clear();
        match reader.read_line(&mut line) { Ok(0) | Err(_) => return, _ => {} }
        let mut req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => { let _ = writeln!(reader.get_mut(), "{}", json!({"error": e.to_string()})); continue; }
        };
        // `via` (quem chamou no audit) so vem da sessao do celular, nunca do pipe.
        if let Some(o) = req.as_object_mut() { o.remove("via"); }
        if req.get("cmd").and_then(|c| c.as_str()) == Some("subscribe") {
            if caller.0.is_some() { return; } // so o dono assina a tela
            let client = req.get("client").and_then(|c| c.as_str()).unwrap_or("gui").to_string();
            // proto >= 2: a GUI aplica `shift` (GUI antiga recebe so `lines`/`rows`).
            let shift_ok = req.get("proto").and_then(|v| v.as_u64()).unwrap_or(1) >= 2;
            return subscribe(srv, reader.into_inner(), client, shift_ok);
        }
        let resp = match std::panic::catch_unwind(AssertUnwindSafe(|| handle(&srv, &req, caller))) {
            Ok(r) => r.unwrap_or_else(|e| json!({"error": e})),
            Err(_) => {
                proto::log(&format!("panic no comando {}", req.get("cmd").and_then(|c| c.as_str()).unwrap_or("?")));
                json!({"error": "erro interno (detalhes em server.log)"})
            }
        };
        let quiet = matches!(req.get("cmd").and_then(|c| c.as_str()), Some("ping" | "list" | "read" | "states" | "events" | "doctor" | "grep" | "last-output" | "last-failure" | "history" | "ext-send"));
        if !quiet { srv.notify(); }
        let mut out = serde_json::to_vec(&resp).unwrap();
        out.push(b'\n');
        if reader.get_mut().write_all(&out).is_err() { return; }
    }
}

/// Empurra um frame por mudanca. Depois do primeiro, cada pane leva so as
/// linhas que mudaram (`rows`), o que corta o trafego e o parse da GUI quando
/// so o prompt pisca.
fn subscribe(srv: Arc<Server>, mut conn: Stream, client: String, shift_ok: bool) {
    let mut last_gen = u64::MAX;
    // A janela nova recebe primeiro o estado das extensoes (visoes, badges).
    let (mut last_event, mut last_ext, mut pending) = {
        let mut m = srv.lock();
        m.subs += 1;
        (m.event_seq, m.ext.seq, m.ext.snapshot())
    };
    let mut sent = Sent::new();
    let mut pause = Duration::from_millis(8);
    loop {
        {
            let mut g = srv.gen.lock().unwrap_or_else(|e| e.into_inner());
            while *g == last_gen { g = srv.cv.wait(g).unwrap_or_else(|e| e.into_inner()); }
            last_gen = *g;
        }
        // Junta rajadas; se montar o frame ficou caro, espera mais (um pane
        // despejando saida nao trava a GUI nem os outros panes).
        std::thread::sleep(pause);
        let t0 = Instant::now();
        let (f, events) = {
            let mut m = srv.lock();
            let f = std::panic::catch_unwind(AssertUnwindSafe(|| frame(&srv, &mut m, &client)))
                .unwrap_or_else(|_| Err("panic montando o frame".into()));
            let ev: Vec<Value> = m.events.iter().filter(|(s, _)| *s > last_event).map(|(_, e)| e.clone()).collect();
            last_event = m.event_seq;
            pending.extend(m.ext.out.iter().filter(|(s, _, _)| *s > last_ext).map(|(_, e, v)| (e.clone(), v.clone())));
            last_ext = m.ext.seq;
            (f, ev)
        };
        pause = (t0.elapsed() * 2).clamp(Duration::from_millis(8), Duration::from_millis(50));
        let mut out = Vec::new();
        let exts = std::mem::take(&mut pending);
        for (e, v) in &exts {
            out.extend(serde_json::to_vec(&json!({"t": "ext", "ext": e, "msg": v})).unwrap());
            out.push(b'\n');
        }
        for e in events {
            let mut e = e;
            e["t"] = json!("event");
            out.extend(serde_json::to_vec(&e).unwrap());
            out.push(b'\n');
        }
        match f {
            Ok(f) => out.extend(encode(&f, &mut sent, shift_ok)),
            Err(e) => out.extend(serde_json::to_vec(&json!({"t": "error", "error": e})).unwrap()),
        }
        out.push(b'\n');
        if conn.write_all(&out).is_err() {
            // A janela fechou: o aviso que ia para ela vira toast.
            for (e, v) in exts.iter().filter(|(_, v)| v["type"] == "notify") { ext_toast(e, v); }
            let mut m = srv.lock();
            m.clients.remove(&client);
            m.subs = m.subs.saturating_sub(1);
            if m.subs == 0 { m.ext.views_closed(); }
            return;
        }
    }
}

fn ext_sink(srv: &Arc<Server>) -> crate::ext::Sink {
    let s = srv.clone();
    Arc::new(move |ext, msg, gen| ext_incoming(&s, &ext, msg, gen))
}

/// Mensagem de uma extensao: vai para as janelas. Sem janela aberta, o server
/// resolve o que da (aviso vira toast, pane abre numa aba); o resto (painel,
/// pergunta, colar) espera a janela, que recebe o estado ao conectar.
fn ext_incoming(srv: &Arc<Server>, ext: &str, msg: Value, gen: u64) {
    let mut m = srv.lock();
    // Agentes abertos (pasta, estado): para uma rotina esperar o agente que
    // voce esta usando no mesmo repositorio. Pane privado fica de fora.
    if msg["type"] == "agents" {
        if !m.ext.has_perm(ext, "agents") { return; }
        let list: Vec<Value> = m.workspaces.iter().flat_map(|w| w.tabs.iter().flat_map(move |t| t.all().into_iter().map(move |id| (w.name.clone(), t.title.clone(), id))))
            .filter_map(|(ws, tab, id)| m.panes.get(&id).filter(|p| !p.private && p.agent.is_some()).map(|p| json!({
                "pane": id, "workspace": ws, "tab": tab, "title": p.title, "cwd": p.cwd, "parent": p.parent,
                "agent": p.agent, "idle_secs": p.last_output.elapsed().as_secs(),
            }))).collect();
        m.ext.send(ext, json!({"type": "agents", "id": msg["id"], "agents": list}));
        return;
    }
    let Some(msg) = m.ext.incoming(ext, msg, gen) else { return };
    // Aviso de extensao: vai para a caixa de entrada e sai sempre pelo cartao
    // do Duck no canto da tela (com ou sem janela; a janela so ve o numero no sino).
    if msg["type"] == "notify" {
        m.inbox.push(json!({
            "kind": "ext", "ext": ext, "title": msg["title"], "body": msg["body"], "color": msg["color"],
            "item": msg["item"], "actions": msg["actions"],
        }));
        drop(m);
        ext_toast(ext, &msg);
        srv.notify();
        return;
    }
    if m.subs == 0 {
        match msg["type"].as_str().unwrap_or("") {
            "notify" => return ext_toast(ext, &msg),
            "open-pane" => {
                drop(m);
                let mut req = json!({"cmd": "spawn", "where": "tab", "argv": msg["cmd"].clone(), "focus": false});
                for k in ["cwd", "title"] { if let Some(v) = msg.get(k) { req[k] = v.clone(); } }
                if let Err(e) = handle(srv, &req, Caller(None)) { proto::log(&format!("extensao {ext}: open-pane: {e}")); }
                srv.notify();
                return;
            }
            _ => {}
        }
    }
    m.ext.push(ext, msg);
    drop(m);
    srv.notify();
}

/// Aviso de extensao no canto da tela (cartao do Duck); os botoes voltam por duck://ext/...
fn ext_toast(ext: &str, m: &Value) {
    let s = |k: &str| m[k].as_str().unwrap_or("").to_string();
    let enc = |x: &str| x.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    let item = s("item");
    let urls: Vec<(String, String)> = m["actions"].as_array().into_iter().flatten()
        .map(|a| (a["title"].as_str().unwrap_or("").to_string(), format!("duck://ext/{ext}/{}/{}", enc(a["id"].as_str().unwrap_or("")), enc(&item)))).collect();
    crate::gui::toast_card(&s("title"), &s("body"), &urls, m["color"].as_str());
}

pub fn run() {
    #[cfg(target_os = "linux")]
    crate::linux::warm();
    // Um server antigo deste perfil (pipe sem a marca do perfil) ainda vivo:
    // nao sobe outro em paralelo (os dois adotariam os mesmos shells).
    if proto::legacy_pipe_name().is_some() && proto::Conn::connect().is_ok() {
        eprintln!("duck server: ja tem um rodando");
        std::process::exit(1);
    }
    let name = proto::pipe_name();
    let ns = name.clone().to_ns_name::<GenericNamespaced>().expect("nome do pipe");
    let listener = match ListenerOptions::new().name(ns).create_sync() {
        Ok(l) => l,
        Err(e) => { eprintln!("duck server: {e} (ja tem um rodando?)"); std::process::exit(1); }
    };
    // Tambem pelo nome antigo, para a janela de antes da atualizacao. Se outra
    // conta deste computador ja usa esse nome, fica so no novo.
    let legacy = proto::legacy_pipe_name().and_then(|n| {
        let ns = n.clone().to_ns_name::<GenericNamespaced>().ok()?;
        ListenerOptions::new().name(ns).create_sync().map_err(|e| proto::log(&format!("pipe antigo {n}: {e} (outra conta com o mesmo usuario?)"))).ok()
    });
    std::panic::set_hook(Box::new(|info| proto::log(&format!("PANIC: {info}"))));
    let token = proto::new_token();
    install_shell_scripts();
    // A nota da porta reserva e deste server: a anterior nao vale mais.
    crate::peer::record_bound("", "", None);
    let (cfg, err) = config::load_config();
    if let Some(e) = err { proto::log(&format!("config: {e}")); }
    let (tx, rx) = channel();
    let secrets = cfg.secret_patterns.iter().filter_map(|r| regex::Regex::new(r).ok()).collect();
    let srv = Arc::new(Server {
        mux: Mutex::new(Mux {
            panes: HashMap::new(), workspaces: Vec::new(), next: 1, size: (100, 30), cell: (9.0, 18.0),
            clients: HashMap::new(), cfg, clipboard: (0, String::new()), events: Vec::new(), event_seq: 0, inbox: Inbox::default(), convs: HashMap::new(), peers: Default::default(), loops: HashMap::new(),
            approvals: Vec::new(), approval_seq: 0, secrets, recovered: 0, resurrect: false, light: false,
            history: load_history(), budget_warned: false, ext: Default::default(), subs: 0, closed: Vec::new(), pip: None, changes: HashMap::new(),
        }),
        gen: Mutex::new(0),
        cv: Condvar::new(),
        tx,
        sync: (Mutex::new(None), Condvar::new()),
    });
    proto::log(&format!("server {} iniciado (pid {})", env!("CARGO_PKG_VERSION"), std::process::id()));
    recover(&srv);
    let listen = srv.lock().cfg.peer_listen.clone();
    let bound = if listen.is_empty() { None } else {
        match crate::peer::bind_listen(&listen) {
            Ok(b) => Some(b),
            Err(e) => { proto::log(&format!("peers: nao escutou: {e}")); None }
        }
    };
    if let Some((l, addr)) = bound {
        let port = crate::peer::port_of(&addr);
        if addr != listen {
            // Outro Duck deste computador (outro usuario) ja usa a porta da
            // config: fica na reserva e, sem nome na config, usa maquina-usuario.
            let mut m = srv.lock();
            let name = (!m.cfg.peer_name_explicit).then(|| crate::peer::user_name(&config::host_name(), &crate::peer::os_user()));
            proto::log(&format!("peers: {listen} ocupada (outro Duck neste computador?): escutando em {addr}{}", name.as_ref().map(|n| format!(" como {n}")).unwrap_or_default()));
            crate::peer::record_bound(&listen, &addr, name.as_deref());
            m.cfg.peer_listen = addr.clone();
            if let Some(n) = name { m.cfg.peer_name = n; }
        }
        { let s = srv.clone(); std::thread::spawn(move || peer_listen(s, l, addr)); }
        // Descoberta (painel Computadores > Procurar): responde nome e endereco, nunca o token.
        let s = srv.clone();
        std::thread::spawn(move || crate::peer::answer_discovery(port, move || {
            let m = s.lock();
            // Em todas as redes: sem endereco, quem procura usa o IP de onde a
            // resposta veio (o da rede dele; o da rota padrao pode nao alcancar).
            let addr = if crate::peer::listens_all(&m.cfg.peer_listen) { String::new() } else { crate::peer::advertised(&m.cfg.peer_listen).unwrap_or_default() };
            (m.cfg.peer_name.clone(), addr)
        }));
    }
    // Relay: alcanca e e alcancado fora da rede local, sem abrir porta.
    let (relay, relay_secret, relay_status) = { let m = srv.lock(); (m.cfg.peer_relay.clone(), m.cfg.peer_relay_secret.clone(), m.peers.relay.clone()) };
    if !relay.is_empty() {
        let s = srv.clone();
        let handle: Arc<dyn Fn(std::net::TcpStream) + Send + Sync> = Arc::new(move |c| peer_conn(&s, c, true));
        let key = crate::secure::my_key();
        std::thread::spawn(move || crate::relay::client_loop(relay, relay_secret, key, relay_status, handle, Arc::new(mobile::relay_tokens)));
    }
    { let s = srv.clone(); std::thread::spawn(move || pair_poll_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || mobile::push_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || event_loop(s, rx)); }
    { let s = srv.clone(); std::thread::spawn(move || agent_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || autosave_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || live_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || changes_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || sync_loop(s)); }
    { let s = srv.clone(); std::thread::spawn(move || { let sink = ext_sink(&s); s.lock().ext.start_all(&sink); s.notify(); }); }
    if let Some(l) = legacy {
        let (srv, token) = (srv.clone(), token.clone());
        std::thread::spawn(move || for conn in l.incoming().flatten() {
            let (s, t) = (srv.clone(), token.clone());
            std::thread::spawn(move || serve_conn(s, conn, t));
        });
    }
    for conn in listener.incoming().flatten() {
        let (s, t) = (srv.clone(), token.clone());
        std::thread::spawn(move || serve_conn(s, conn, t));
    }
}

/// A pasta pedida serve de cwd local? No Windows, "/..." e caminho do WSL (vai pelo `--cd` do dominio) e nao
/// serve; no Linux e no macOS, caminho absoluto e o normal.
fn cwd_local_ok(c: &str) -> bool {
    (!cfg!(windows) || !c.starts_with('/')) && std::path::Path::new(c).exists()
}

#[cfg(test)]
pub(crate) mod testkit {
    //! Server de mentira para testes e benchmark: panes sem host, o mesmo
    //! caminho de feed e de frame do server de verdade.
    use super::*;

    pub(crate) fn mux(cfg: Config, size: (u16, u16)) -> Mux {
        Mux {
            panes: HashMap::new(), workspaces: vec![], next: 1, size, cell: (9.0, 18.0), clients: HashMap::new(), cfg,
            clipboard: (0, String::new()), events: vec![], event_seq: 0, inbox: Inbox::default(), convs: HashMap::new(), peers: Default::default(), loops: HashMap::new(), approvals: vec![], approval_seq: 0,
            secrets: vec![], recovered: 0, resurrect: false, light: false, history: vec![], budget_warned: false, ext: Default::default(), subs: 0, closed: Vec::new(), pip: None, changes: HashMap::new(),
        }
    }

    pub(crate) fn cfg() -> Config {
        let lua = mlua::Lua::new();
        let mut c = config::parse(&lua.create_table().unwrap());
        // Testes nao escrevem no audit.log do usuario.
        c.audit = false;
        c
    }

    pub(crate) fn server(size: (u16, u16)) -> Arc<Server> {
        let (tx, _rx) = channel();
        Arc::new(Server { mux: Mutex::new(mux(cfg(), size)), gen: Mutex::new(0), cv: Condvar::new(), tx, sync: (Mutex::new(None), Condvar::new()) })
    }

    /// `n` panes numa aba so (splits alternados), no workspace "default".
    pub(crate) fn add_panes(srv: &Arc<Server>, n: usize) -> Vec<Id> {
        let mut m = srv.lock();
        let mut ids = Vec::new();
        for _ in 0..n {
            let id = m.next;
            m.next += 1;
            let (tx, _rx) = channel::<Io>();
            let p = new_pane(srv, &m, id, tx, None, PaneMeta::default(), None, 80, 24);
            m.panes.insert(id, p);
            ids.push(id);
        }
        let mut root = Node::Leaf(ids[0]);
        for (i, id) in ids.iter().enumerate().skip(1) { root.split_leaf(ids[(i - 1) / 2 * 2], *id, i % 2 == 1); }
        let mut tab = Tab::new(ids[0], "");
        tab.root = root;
        m.workspaces.push(Workspace { name: "default".into(), tabs: vec![tab], active: 0 });
        ids
    }

    /// Saida tipica: seq, log colorido, erro do rustc, linha longa (quebra), 256/truecolor.
    pub(crate) fn sample_output(n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n + 1024);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut i = 0u64;
        while out.len() < n {
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            let l = match x % 8 {
                0..=2 => format!("{i}\r\n"),
                3 | 4 => format!("\x1b[2m2026-11-10T12:{:02}:{:02}\x1b[0m \x1b[32mINFO\x1b[0m \x1b[36mduck::server\x1b[0m: frame built in {} us for pane {}\r\n", i % 60, x % 60, x % 9000, i % 7),
                5 => format!("\x1b[1;31merror[E0308]\x1b[0m: \x1b[1mmismatched types\x1b[0m\r\n   \x1b[1;34m-->\x1b[0m src/server.rs:{}:{}\r\n", x % 4000, i % 80),
                6 => { let w = ["lorem", "ipsum", "dolor", "sit", "amet", "consectetur", "adipiscing", "elit"]; let k = 30 + (x % 40) as usize;
                       let mut s: String = (0..k).map(|j| w[(j + i as usize) % 8]).collect::<Vec<_>>().join(" "); s.push_str("\r\n"); s }
                _ => format!("\x1b[38;5;{}m██\x1b[0m \x1b[48;2;10;20;{}m truecolor {} \x1b[0m \x1b[4munder\x1b[24m \x1b[7minv\x1b[27m ok\r\n", x % 256, x % 200, i),
            };
            out.extend_from_slice(l.as_bytes());
            i += 1;
        }
        out
    }

    pub(crate) fn feed_all(srv: &Arc<Server>, id: Id, data: &[u8], chunk: usize) {
        for c in data.chunks(chunk) { feed(srv, id, c, false); }
    }

    /// Um frame para o cliente pelo mesmo caminho do subscribe; (bytes, tempo com o lock).
    pub(crate) type Sent = super::Sent;
    pub(crate) fn client_frame(srv: &Arc<Server>, client: &str, sent: &mut Sent) -> (Vec<u8>, Duration) {
        let t0 = Instant::now();
        let f = { let mut m = srv.lock(); frame(srv, &mut m, client) };
        let locked = t0.elapsed();
        (encode(&f.unwrap(), sent, true), locked)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tab_vira_espaco_na_celula_e_nao_empurra_a_linha() {
        use alacritty_terminal::event::VoidListener;
        let size = Dims { cols: 20, lines: 2 };
        let mut t = Term::new(alacritty_terminal::term::Config::default(), &size, VoidListener);
        let mut p = super::ansi::Processor::<super::ansi::StdSyncHandler>::new();
        p.advance(&mut t, b"a\tb\tc");
        let row = &t.grid()[Line(0)];
        let runs = row_runs(row, 20);
        let text: String = runs.iter().map(|r| format!("{}:{}|", r.0, r.1)).collect();
        assert!(!text.contains('\t'), "{text}");
        // O "b" fica na coluna 8 e o "c" na 16, como no grid.
        let all: String = { let mut v = vec![' '; 20]; for r in &runs { for (i, ch) in r.1.chars().enumerate() { v[r.0 + i] = ch; } } v.into_iter().collect() };
        assert_eq!(all.trim_end(), "a       b       c");
    }

    use super::*;

    #[test]
    fn audit_do_celular() {
        let l = audit_line(Caller(None), &json!({"cmd": "read", "pane": 3, "via": "mobile:pixel"})).unwrap();
        assert_eq!(l["caller"], "mobile:pixel");
        assert!(audit_line(Caller(None), &json!({"cmd": "read", "pane": 3})).is_none(), "leitura comum nao audita");
        let l = audit_line(Caller(None), &json!({"cmd": "file-put", "data": "QUJD", "via": "mobile:pixel"})).unwrap();
        assert_eq!(l["req"]["data"], "<4 bytes base64>");
        assert!(audit_line(Caller(Some(2)), &json!({"cmd": "send", "text": "x"})).unwrap().get("caller").is_none());
    }

    #[test]
    fn restore_warning_perfil_sem_hooks() {
        let dir = std::env::temp_dir().join(format!("duck-restore-{}", std::process::id())).join(".claude-totvs");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = Agent { name: "claude".into(), config_dir: Some(dir.to_string_lossy().to_string()), ..Default::default() };
        let settings = dir.join("settings.json");
        let msg = restore_warning(&a, &[]);
        assert!(msg.contains(&format!("nao estao instalados em {}", settings.display())), "{msg}");
        assert!(msg.contains(&crate::cli::hooks_fix_cmd(&settings)), "{msg}");
        // Segundo pane do mesmo perfil: nao repete o aviso longo.
        let again = restore_warning(&a, &[]);
        assert!(!again.contains("Para instalar"), "{again}");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn clear_scrollback_drops_old_marks() {
        let mk = |prompt, out: Option<i64>, end: Option<i64>| Mark { prompt, out_start: out, out_end: end, exit: end.map(|_| 0), ..Default::default() };
        // Dois comandos velhos no historico, um rodando que comecou nele, o prompt atual na tela.
        let mut marks = vec![mk(10, Some(11), Some(20)), mk(20, Some(21), Some(95)), mk(95, Some(96), None), mk(130, None, None)];
        // `clear`: o historico (100 linhas) some.
        shift_marks(&mut marks, 100);
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert_eq!(marks[0].prompt, i64::MIN / 2); // rodando: fica, sem prompt
        assert_eq!(marks[0].out_start, Some(0));
        assert_eq!(marks[1].prompt, 30);
    }

    #[test]
    fn loop_label_and_check() {
        let mut l = LoopRun { pane: 1, check: "x".into(), max: 5, iter: 0, phase: "agent".into(), sent_at: 0, started: 0, last_exit: None, last_out: String::new() };
        assert_eq!(l.label(), "⟳ 1/5");
        l.iter = 2; l.phase = "passed".into();
        assert_eq!(l.label(), "✓ 2/5");
        assert!(!l.active());
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
        let cmd = if cfg!(windows) { "Write-Output ok; exit 3" } else { "echo ok; exit 3" };
        let (code, out) = run_check(cmd, ".", &[]);
        assert_eq!((code, out.trim()), (3, "ok"));
    }

    #[test]
    fn layout_split_remove_adjust() {
        let mut n = Node::Leaf(1);
        assert!(n.split_leaf(1, 2, true));
        assert!(n.split_leaf(2, 3, false));
        let area = Rect { x: 0, y: 0, w: 101, h: 41 };
        let mut out = Vec::new();
        n.layout(area, &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].1, Rect { x: 0, y: 0, w: 50, h: 41 });
        assert_eq!(out[1].1.x, 51);
        assert_eq!(out[2].1.y, out[1].1.h + 1);
        assert!(n.adjust(area, 1, true, 10));
        let mut out2 = Vec::new();
        n.layout(area, &mut out2);
        assert_eq!(out2[0].1.w, 60);
        let n = n.remove(2).unwrap();
        assert_eq!(n.leaves(), vec![1, 3]);
        assert!(n.remove(1).unwrap().remove(3).is_none());
    }

    #[test]
    fn colors_and_cmd() {
        assert_eq!(idx256(16), 0);
        assert_eq!(idx256(231), 0xffffff);
        assert_eq!(idx256(1), pal(1));
        assert_eq!(split_cmd("claude --resume 'a b'"), vec!["claude", "--resume", "a b"]);
        let ag = Agent { name: "claude".into(), session: Some("abc".into()), config_dir: Some("C:/p".into()), ..Default::default() };
        let env = if cfg!(windows) { "$env:CLAUDE_CONFIG_DIR='C:/p'; " } else { "CLAUDE_CONFIG_DIR='C:/p' " };
        assert_eq!(resume_line(&[], &ag, "--dangerously-skip-permissions").unwrap(), format!("{env}claude --resume abc --dangerously-skip-permissions\r"));
        assert_eq!(resume_line(&[], &ag, "").unwrap(), format!("{env}claude --resume abc\r"));
        let wsl = vec!["wsl.exe".to_string()];
        assert_eq!(resume_line(&wsl, &ag, "").unwrap(), "CLAUDE_CONFIG_DIR='C:/p' claude --resume abc\r");
        // Os outros agentes: cada um retoma do seu jeito, sem as opcoes do Claude.
        let other = |name: &str| Agent { name: name.into(), session: Some("s1".into()), ..Default::default() };
        assert_eq!(resume_line(&[], &other("codex"), "--dangerously-skip-permissions").unwrap(), "codex resume s1\r");
        assert_eq!(resume_line(&[], &other("gemini"), "").unwrap(), "gemini --resume s1\r");
        assert_eq!(resume_line(&[], &other("kiro-cli"), "").unwrap(), "kiro-cli chat --resume\r");
        let doms = vec![config::Domain { name: "Linux".into(), cmd: ["wsl.exe", "-d", "Ubuntu", "--cd", "~"].map(String::from).to_vec(), background: None, tab_color: None, reconnect: false }];
        assert_eq!(wsl_domain(&doms, "ubuntu").as_deref(), Some("Linux"));
        assert_eq!(wsl_domain(&doms, "Debian"), None);
        let c = vec![(3, vec!["ComponentesUI".into(), "rails".into()]), (5, vec!["MinhasCompras".into()]), (7, vec!["Componentes".into()])];
        assert_eq!(pick_agent(&c, "componentes"), Ok(7));
        assert_eq!(pick_agent(&c, "compras"), Ok(5));
        assert_eq!(pick_agent(&c, "3"), Ok(3));
        assert!(pick_agent(&c, "comp").unwrap_err().contains("mais de um"));
        assert!(pick_agent(&c, "xyz").unwrap_err().contains("Abertos: 3"));
        // Sem acento, sem os simbolos do titulo, numero com #.
        let c = vec![(2, vec!["◐ Isolamento de ambientes".into()]), (4, vec!["Notificações".into(), "Ferrum|Git".into()])];
        assert_eq!(pick_agent(&c, "isolamento"), Ok(2));
        assert_eq!(pick_agent(&c, "Isolamento de Ambientes"), Ok(2));
        assert_eq!(pick_agent(&c, "notificacoes"), Ok(4));
        assert_eq!(pick_agent(&c, "ferrum"), Ok(4));
        assert_eq!(pick_agent(&c, "#2"), Ok(2));
        assert!(pick_agent(&c, "o").unwrap_err().contains("renomeie a aba"));
        assert_eq!(fold("  ✳  Instalação   do Slack "), "instalacao do slack");
        assert_eq!(percent_decode("/C:/My%20Dir"), "/C:/My Dir");
    }

    #[test]
    fn osc_parsing() {
        let data = b"a\x1b]133;A\x07b\x1b]7;file://pc/C:/x%20y\x1b\\c\x1b]133;D;2\x07";
        let ev = osc_events(data);
        assert_eq!(ev.len(), 3);
        assert!(matches!(ev[0].1, Osc::Prompt));
        assert!(matches!(&ev[1].1, Osc::Cwd(c) if c == "C:/x y"));
        assert!(matches!(ev[2].1, Osc::CmdEnd(2)));
        assert_eq!(ev[0].0, 9); // logo depois do BEL
    }

    #[test]
    fn osc_agent_state() {
        let ev = osc_events(b"x\x1b]7501;state=working;app=aider\x07y\x1b]7501;state=blocked;msg=rodar: a; b\x1b\\");
        assert_eq!(ev.len(), 2);
        assert!(matches!(&ev[0].1, Osc::Agent(a) if a.state == "working" && a.app.as_deref() == Some("aider") && a.msg.is_none()));
        // msg vai ate o fim, com ';'.
        assert!(matches!(&ev[1].1, Osc::Agent(a) if a.state == "blocked" && a.msg.as_deref() == Some("rodar: a; b")));
        assert_eq!(parse_agent_osc("app=x;state=DONE"), Some(AgentOsc { state: "done".into(), app: Some("x".into()), msg: None }));
        assert_eq!(parse_agent_osc("state=none").map(|a| a.state), Some("none".into()));
        // Estado desconhecido ou ausente: ignorado.
        assert_eq!(parse_agent_osc("state=dancing"), None);
        assert_eq!(parse_agent_osc("app=x"), None);
        assert!(osc_events(b"\x1b]7501;state=bogus\x07").is_empty());
    }

    #[test]
    fn queue_ops() {
        let mut q: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(queue_op(&mut q, "up", 2), Ok(None));
        assert_eq!(q, ["a", "c", "b"]);
        assert_eq!(queue_op(&mut q, "up", 0), Ok(None)); // o primeiro fica
        assert_eq!(q, ["a", "c", "b"]);
        assert_eq!(queue_op(&mut q, "rm", 1), Ok(Some("c".into())));
        assert_eq!(queue_op(&mut q, "now", 0), Ok(Some("a".into())));
        assert_eq!(q, ["b"]);
        assert!(queue_op(&mut q, "rm", 5).is_err());
        assert!(queue_op(&mut q, "xx", 0).is_err());
    }

    #[test]
    fn done_visto_vira_idle() {
        let mut a = Agent { state: "done".into(), since: 1, done_at: Some(1), ..Default::default() };
        assert!(mark_seen(&mut a));
        assert_eq!(a.state, "idle");
        assert!(a.since > 1);
        assert_eq!(a.done_at, Some(1)); // o wait --state done ainda ve que terminou
        assert!(!mark_seen(&mut a));
        for st in ["blocked", "working"] {
            let mut a = Agent { state: st.into(), ..Default::default() };
            assert!(!mark_seen(&mut a));
            assert_eq!(a.state, st);
        }
        // Rollup: pede > terminou (nao visto) > trabalhando > parado.
        let w = ["idle", "working", "done", "blocked", "working"].iter().fold(String::new(), |b, s| worst_state(b, s.to_string()));
        assert_eq!(w, "blocked");
        assert_eq!(worst_state("idle".into(), "done".into()), "done");
        assert_eq!(worst_state("working".into(), String::new()), "working");
    }

    #[test]
    fn why_helpers() {
        assert_eq!(title_glyph("⠋ claude").1, "spinner: trabalhando");
        assert_eq!(title_glyph("✳ Claude Code").1, "✳: parado");
        assert_eq!(title_glyph("").0, "");
        assert_eq!(blocked_hint("bla\nDo you want to proceed?"), Some("Do you want to"));
        assert_eq!(blocked_hint("nada"), None);
        assert_eq!(fmt_ago(40), "40s");
        assert_eq!(fmt_ago(7200), "2h");
    }

    #[test]
    fn osc_input_start() {
        let ev = osc_events(b"\x1b]133;A\x07PS> \x1b]133;B\x07ls\x1b]133;C\x07");
        assert!(matches!(ev[1].1, Osc::InputStart));
        assert!(matches!(ev[2].1, Osc::CmdStart));
    }

    #[test]
    fn node_replace() {
        let mut n = Node::Leaf(1);
        n.split_leaf(1, 2, true);
        assert!(n.replace(2, 9));
        assert_eq!(n.leaves(), vec![1, 9]);
    }

    #[test]
    fn clean_strips_controls() {
        assert_eq!(clean("ti\x1b]52;c;ZWNobw==\x07tulo\u{9b}", 100), "ti]52;c;ZWNobw==tulo");
    }

    #[test]
    fn mask_hides_tokens_across_runs() {
        // Token quebrado em dois runs (cores diferentes) e um texto comum.
        let run = |c: usize, t: &str, fg: i64, fl: u16| Run(c, t.into(), fg, -2, fl, None);
        let mut row = vec![run(0, "export T=ghp_abcdefghij", -1, 0), run(23, "klmnopqrstuvwxyz0123456789", 5, 1), run(50, " fim", -1, 0)];
        let found = mask_row(&mut row, crate::config::screen_secrets());
        assert_eq!(found.len(), 1);
        assert_eq!(row[0].1, "export T=••••••••••••••");
        assert!(row[1].1.chars().all(|c| c == '•'));
        assert_eq!(row[2].1, " fim");
        let mut plain = vec![run(0, "git log --oneline 2cfc632", -1, 0)];
        assert!(mask_row(&mut plain, crate::config::screen_secrets()).is_empty());
        // PAT novo do Azure DevOps (84 com AZDO) e chave AWS.
        let pat = format!("{}AZDO{}", "A1b2".repeat(13), "x9Y8".repeat(7));
        let mut az = vec![run(0, &format!("pat {pat}"), -1, 0), run(100, "AKIAABCDEFGHIJKLMNOP", -1, 0)];
        assert_eq!(mask_row(&mut az, crate::config::screen_secrets()).len(), 2);
    }

    /// A tela do cliente depois de aplicar o frame como a GUI aplica
    /// (`lines` inteiro, ou `shift` + `rows` sobre o que ele ja tinha).
    fn apply(view: &mut HashMap<u64, Vec<Value>>, bytes: &[u8]) -> Value {
        let f: Value = serde_json::from_slice(bytes).expect("frame e JSON valido");
        for p in f["panes"].as_array().unwrap() {
            let id = p["id"].as_u64().unwrap();
            let h = p["h"].as_u64().unwrap() as usize;
            if let Some(l) = p.get("lines") { view.insert(id, l.as_array().unwrap().clone()); continue; }
            let v = view.get_mut(&id).expect("rows sem base");
            let k = p["shift"].as_u64().unwrap_or(0) as usize;
            v.drain(..k.min(v.len()));
            v.resize(h, json!([]));
            for (i, r) in p["rows"].as_object().unwrap() { v[i.parse::<usize>().unwrap()] = r.clone(); }
        }
        f
    }

    /// Tela inteira de agora (cliente novo).
    fn truth(srv: &Arc<Server>) -> HashMap<u64, Vec<Value>> {
        let mut v = HashMap::new();
        apply(&mut v, &testkit::client_frame(srv, "verdade", &mut Sent::new()).0);
        v
    }

    fn row_text(r: &Value) -> String { r.as_array().unwrap().iter().map(|x| x[1].as_str().unwrap().to_string()).collect() }

    #[test]
    fn frame_diff_sends_only_changed_rows() {
        let srv = testkit::server((20, 5));
        let id = testkit::add_panes(&srv, 1)[0];
        let mut sent = Sent::new();
        let f1 = apply(&mut HashMap::new(), &testkit::client_frame(&srv, "a", &mut sent).0);
        assert!(f1["panes"][0].get("lines").is_some()); // primeiro: tela inteira
        assert_eq!(f1["t"], "frame");
        assert_eq!(f1["workspace"], "default");
        feed(&srv, id, b"\x1b[3;1Hoi", false);
        let f2: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut sent).0).unwrap();
        assert!(f2["panes"][0].get("lines").is_none());
        let rows = f2["panes"][0]["rows"].as_object().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(row_text(&rows["2"]).trim_end(), "oi");
        // Nada mudou: nenhuma linha.
        let f3: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut sent).0).unwrap();
        assert!(f3["panes"][0]["rows"].as_object().unwrap().is_empty());
    }

    #[test]
    fn turno_do_agente_vai_para_o_relatorio() {
        let srv = testkit::server((20, 8));
        let id = testkit::add_panes(&srv, 1)[0];
        let set = |state: &str, extra: Value| {
            let mut req = json!({"cmd": "set-state", "pane": id, "state": state, "agent": "codex", "source": "hook", "session": "s9"});
            for (k, v) in extra.as_object().unwrap() { req[k] = v.clone(); }
            handle(&srv, &req, Caller(None)).unwrap();
        };
        let back = |secs: u64| { let mut m = srv.lock(); let a = m.panes.get_mut(&id).unwrap().agent.as_mut().unwrap(); a.since -= secs; };
        let mine = || TURNS.lock().unwrap().iter().filter(|(p, _)| *p == id).map(|(_, v)| v.clone()).collect::<Vec<_>>();
        set("idle", json!({}));
        set("working", json!({}));
        back(40);
        // Esperando aprovacao nao conta; volta a trabalhar mais 20s.
        set("blocked", json!({}));
        back(500);
        set("working", json!({}));
        back(20);
        // Os tokens do Stop chegam no mesmo set-state: entram no registro.
        set("done", json!({"session_tokens": 1234}));
        let t = mine();
        assert_eq!(t.len(), 1, "{t:?}");
        assert_eq!((t[0]["secs"].as_u64(), t[0]["tokens"].as_u64(), t[0]["agent"].as_str(), t[0]["session"].as_str()), (Some(60), Some(1234), Some("codex"), Some("s9")));
        // Repaint curto da heuristica nao vira turno.
        set("working", json!({"source": "auto"}));
        back(1);
        set("idle", json!({"source": "auto"}));
        assert_eq!(mine().len(), 1);
        // Agente fechado no meio do trabalho: o turno grava assim mesmo.
        set("working", json!({}));
        back(30);
        set("none", json!({}));
        let t = mine();
        assert_eq!(t.len(), 2);
        assert_eq!(t[1]["secs"].as_u64(), Some(31));
    }

    #[test]
    fn imagem_no_frame_e_pelo_cmd_image() {
        use base64::Engine;
        let srv = testkit::server((20, 8));
        let id = testkit::add_panes(&srv, 1)[0];
        handle(&srv, &json!({"cmd": "resize", "cols": 20, "rows": 8, "cell_w": 10, "cell_h": 20}), Caller(None)).unwrap();
        // PNG 30x40 px = 3x2 celulas de 10x20.
        let img = image::RgbaImage::from_pixel(30, 40, image::Rgba([0, 128, 255, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        feed(&srv, id, format!("ab\x1b_Ga=T,f=100,q=2;{b64}\x1b\\Z").as_bytes(), false);
        let f: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut Sent::new()).0).unwrap();
        let ims = f["panes"][0]["images"].as_array().expect("imagens no frame").clone();
        assert_eq!(ims.len(), 1);
        // [id, topo, coluna, colunas, linhas, w, h]: comeca na linha 0, coluna 2.
        assert_eq!(&ims[0].as_array().unwrap()[1..], &[json!(0), json!(2), json!(3), json!(2), json!(30), json!(40)]);
        // O cursor ficou na ultima linha da imagem, depois dela: o "Z" vai la.
        let text = pane_text(&srv.lock().panes[&id].vt().term, None);
        assert!(text.lines().nth(1).unwrap().ends_with('Z'));
        // A marca nao vira link na tela.
        assert!(!f["panes"][0].to_string().contains("duckimg"));
        let r = handle(&srv, &json!({"cmd": "image", "pane": id, "id": ims[0][0]}), Caller(None)).unwrap();
        assert_eq!((r["w"].as_u64(), r["h"].as_u64()), (Some(30), Some(40)));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(r["png"].as_str().unwrap()).unwrap(), png);
        // Rolou: a linha de cima saiu, a de baixo continua (topo negativo).
        feed(&srv, id, b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7", false);
        let f: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut Sent::new()).0).unwrap();
        assert_eq!(f["panes"][0]["images"][0][1], json!(-1));
        // Mais uma linha: saiu da tela (continua no historico, mas nao aparece).
        feed(&srv, id, b"\r\n8", false);
        let f: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut Sent::new()).0).unwrap();
        assert!(f["panes"][0]["images"].is_null(), "{}", f["panes"][0]["images"]);
        // clear: a imagem some junto com o texto.
        feed(&srv, id, format!("\x1b_Ga=T,f=100,q=2;{b64}\x1b\\").as_bytes(), false);
        let f: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut Sent::new()).0).unwrap();
        assert!(f["panes"][0]["images"].is_array());
        feed(&srv, id, b"\x1b[H\x1b[2J", false);
        let f: Value = serde_json::from_slice(&testkit::client_frame(&srv, "a", &mut Sent::new()).0).unwrap();
        assert!(f["panes"][0]["images"].is_null());
    }

    #[test]
    fn plan_rows_shift() {
        // Subiu 2 linhas e entrou 2 novas: so as 2 novas vao.
        assert_eq!(plan_rows(&[1, 2, 3, 4, 5], &[3, 4, 5, 6, 7], true), (2, vec![3, 4]));
        assert_eq!(plan_rows(&[1, 2, 3, 4, 5], &[3, 4, 5, 6, 7], false).0, 0);
        // Sem deslocamento que ajude: so o que mudou.
        assert_eq!(plan_rows(&[1, 2, 3], &[1, 9, 3], true), (0, vec![1]));
        // Linhas em branco repetidas (mesmo hash) nao enganam: o resto vai.
        let (k, send) = plan_rows(&[0, 0, 0, 1], &[0, 1, 0, 0], true);
        let prev = [0, 0, 0, 1];
        let cur = [0, 1, 0, 0];
        for i in 0..4 { if !send.contains(&i) { assert_eq!(cur[i], prev[i + k]); } }
    }

    /// Nenhuma linha velha na tela do cliente: rolagem, clear, tela
    /// alternativa, resize, scrollback e dois clientes em ritmos diferentes,
    /// com e sem `shift`.
    #[test]
    fn frame_rows_never_stale() {
        let srv = testkit::server((60, 16));
        let ids = testkit::add_panes(&srv, 2);
        let mut a = (Sent::new(), HashMap::new());
        let mut b = (Sent::new(), HashMap::new());
        let mut old = (Sent::new(), HashMap::new()); // GUI antiga: sem shift
        let data = testkit::sample_output(64 << 10);
        let steps: Vec<Box<dyn Fn(&Arc<Server>)>> = vec![
            Box::new(|s| { feed(s, ids[0], b"linha 1\r\nlinha 2\r\n", false); }),
            Box::new(|s| { feed(s, ids[0], &data[..4000], false); }),
            Box::new(|s| { feed(s, ids[1], &data[4000..9000], false); }),
            Box::new(|s| { feed(s, ids[0], b"\x1b[2J\x1b[H", false); }),
            Box::new(|s| { feed(s, ids[0], b"depois do clear\r\n", false); }),
            Box::new(|s| { feed(s, ids[0], &data[9000..20000], false); }),
            Box::new(|s| { feed(s, ids[0], b"\x1b[3J", false); }),
            Box::new(|s| { feed(s, ids[1], b"\x1b[?1049h\x1b[Htela alt\r\n\x1b[5;5H\x1b[31mvermelho", false); }),
            Box::new(|s| { feed(s, ids[1], b"\x1b[?1049l", false); }),
            Box::new(|s| { s.lock().size = (50, 12); }),
            Box::new(|s| { feed(s, ids[0], &data[20000..30000], false); }),
            Box::new(|s| { handle(s, &json!({"cmd": "scroll", "pane": ids[0], "delta": 7}), Caller(None)).unwrap(); }),
            Box::new(|s| { feed(s, ids[0], &data[30000..36000], false); }),
            Box::new(|s| { handle(s, &json!({"cmd": "scroll", "pane": ids[0], "to": "bottom"}), Caller(None)).unwrap(); }),
            Box::new(|s| { feed(s, ids[0], b"\x1b[1;1H\x1b[2Kprimeira\x1b[10;1Hdez\x1b[K", false); }),
            Box::new(|s| { s.lock().size = (60, 16); }),
            Box::new(|s| { feed(s, ids[1], &data[36000..64000], false); }),
        ];
        for (n, step) in steps.iter().enumerate() {
            step(&srv);
            let t = truth(&srv);
            let (bytes, _) = testkit::client_frame(&srv, "a", &mut a.0);
            apply(&mut a.1, &bytes);
            assert_eq!(a.1, t, "cliente a, passo {n}");
            // O segundo cliente pula frames (os passos se acumulam no dele).
            if n % 3 == 2 {
                apply(&mut b.1, &testkit::client_frame(&srv, "b", &mut b.0).0);
                assert_eq!(b.1, t, "cliente b, passo {n}");
            }
            let f = { let mut m = srv.lock(); frame(&srv, &mut m, "old").unwrap() };
            let bytes = encode(&f, &mut old.0, false);
            assert!(!String::from_utf8_lossy(&bytes).contains("\"shift\""));
            apply(&mut old.1, &bytes);
            assert_eq!(old.1, t, "cliente sem shift, passo {n}");
        }
        // Rolando saida: o cliente com shift recebe so as linhas novas.
        feed(&srv, ids[0], b"\r\nmais uma\r\n", false);
        let (bytes, _) = testkit::client_frame(&srv, "a", &mut a.0);
        let f = apply(&mut a.1, &bytes);
        assert_eq!(a.1, truth(&srv));
        let p = f["panes"].as_array().unwrap().iter().find(|p| p["id"] == ids[0]).unwrap();
        assert!(p["shift"].as_u64().unwrap_or(0) >= 1, "{p}");
        assert!(p["rows"].as_object().unwrap().len() <= 3, "{}", p["rows"]);
    }

    #[test]
    fn vt_gen_follows_mutation() {
        let srv = testkit::server((20, 5));
        let id = testkit::add_panes(&srv, 1)[0];
        let vt = srv.lock().panes[&id].vt.clone();
        let g0 = lock_vt(&vt).gen;
        { let g = lock_vt(&vt); let _ = g.term.history_size(); }
        assert_eq!(lock_vt(&vt).gen, g0); // so leitura
        feed(&srv, id, b"x", false);
        assert_ne!(lock_vt(&vt).gen, g0);
    }

    #[test]
    fn screen_hint_cached_until_output() {
        let srv = testkit::server((40, 14));
        let id = testkit::add_panes(&srv, 1)[0];
        let mut m = srv.lock();
        let p = m.panes.get_mut(&id).unwrap();
        assert_eq!(screen_hint(p), None);
        drop(m);
        feed(&srv, id, format!("{}Do you want to proceed?\r\n", "\r\n".repeat(30)).as_bytes(), false);
        let mut m = srv.lock();
        let p = m.panes.get_mut(&id).unwrap();
        assert_eq!(screen_hint(p), Some("Do you want to"));
        let gen = p.tail.unwrap().0;
        assert_eq!(screen_hint(p), Some("Do you want to"));
        assert_eq!(p.tail.unwrap().0, gen);
    }

    #[test]
    fn later_runs_in_order() {
        let (tx, rx) = channel();
        for (ms, n) in [(40u64, 2), (10, 1), (70, 3)] {
            let tx = tx.clone();
            later(Duration::from_millis(ms), move || { let _ = tx.send(n); });
        }
        let got: Vec<i32> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(2)).unwrap()).collect();
        assert_eq!(got, vec![1, 2, 3]);
        // Atrasado: a thread so ve as tarefas depois que todas venceram
        // (o que acontecia no runner do macOS). Ainda na ordem do prazo.
        let (tx, rx) = channel();
        let now = Instant::now();
        {
            let mut g = LATER.lock().unwrap();
            for (back, n) in [(10u64, 2), (30, 1), (5, 3)] {
                let tx = tx.clone();
                g.push((now - Duration::from_millis(back), Box::new(move || { let _ = tx.send(n); })));
            }
        }
        LATER_CV.notify_one();
        let got: Vec<i32> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(2)).unwrap()).collect();
        assert_eq!(got, vec![1, 2, 3]);
    }

    /// Benchmark: `cargo test --profile quick bench_pipeline -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_pipeline() {
        use testkit::*;
        let mb = |b: usize, d: Duration| b as f64 / 1_048_576.0 / d.as_secs_f64();
        let data = sample_output(16 << 20);
        let nl = data.iter().filter(|&&b| b == b'\n').count();
        // 1) feed: um pane 120x40, pedacos de 16 KB.
        let srv = server((120, 40));
        let ids = add_panes(&srv, 1);
        { let mut s = HashMap::new(); client_frame(&srv, "a", &mut s); }
        let t = Instant::now();
        feed_all(&srv, ids[0], &data, 16 << 10);
        let d = t.elapsed();
        println!("feed: {:.1} MB/s, {:.0} linhas/s", mb(data.len(), d), nl as f64 / d.as_secs_f64());
        // 2) frames: 4 panes em 240x66, 8 KB de saida num pane entre frames.
        for clients in [1usize, 3] {
            let srv = server((240, 66));
            let ids = add_panes(&srv, 4);
            let mut sent: Vec<_> = (0..clients).map(|_| HashMap::new()).collect();
            for (c, s) in sent.iter_mut().enumerate() { client_frame(&srv, &format!("c{c}"), s); }
            for id in &ids { feed_all(&srv, *id, &data[..256 << 10], 4096); }
            for (c, s) in sent.iter_mut().enumerate() { client_frame(&srv, &format!("c{c}"), s); }
            let (mut n, mut bytes, mut locked) = (0usize, 0usize, Duration::ZERO);
            let t = Instant::now();
            for chunk in data[..4 << 20].chunks(8 << 10) {
                feed(&srv, ids[0], chunk, false);
                for (c, s) in sent.iter_mut().enumerate() {
                    let (b, l) = client_frame(&srv, &format!("c{c}"), s);
                    n += 1; bytes += b.len(); locked += l;
                }
            }
            let d = t.elapsed();
            println!("stream {clients} cliente(s): {:.1} us/frame (lock {:.1} us), {} bytes/frame, {:.1} MB/s de saida",
                d.as_micros() as f64 / n as f64, locked.as_micros() as f64 / n as f64, bytes / n, mb(4 << 20, d));
            // Sem mudanca nenhuma (bell, foco, estado de agente).
            let t = Instant::now();
            let (mut bytes, mut n) = (0, 0);
            for _ in 0..500 { for (c, s) in sent.iter_mut().enumerate() { bytes += client_frame(&srv, &format!("c{c}"), s).0.len(); n += 1; } }
            println!("ocioso {clients} cliente(s): {:.1} us/frame, {} bytes/frame", t.elapsed().as_micros() as f64 / n as f64, bytes / n);
        }
        // Saida pingando (agente, log): ~3 linhas por frame. Com e sem `shift` (GUI antiga).
        let srv = server((240, 66));
        let ids = add_panes(&srv, 4);
        for id in &ids { feed_all(&srv, *id, &data[..256 << 10], 4096); }
        let (mut a, mut b) = (Sent::new(), Sent::new());
        let enc_old = |s: &mut Sent| { let f = { let mut m = srv.lock(); frame(&srv, &mut m, "old").unwrap() }; encode(&f, s, false).len() };
        client_frame(&srv, "new", &mut a);
        enc_old(&mut b);
        let (mut na, mut nb) = (0, 0);
        for c in data[1 << 20..].chunks(160).take(500) {
            feed(&srv, ids[0], c, false);
            na += client_frame(&srv, "new", &mut a).0.len();
            nb += enc_old(&mut b);
        }
        println!("pingando: {} bytes/frame com shift, {} sem", na / 500, nb / 500);
        // 3) concorrencia: 4 panes despejando saida, 3 janelas, um comando leve a cada 5ms.
        let srv = server((240, 66));
        let ids = add_panes(&srv, 4);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let data = Arc::new(data);
        let mut hs = Vec::new();
        for id in ids.clone() {
            let (srv, stop, fed, data) = (srv.clone(), stop.clone(), fed.clone(), data.clone());
            hs.push(std::thread::spawn(move || {
                let mut off = (id as usize * 997) % data.len();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let end = (off + 16384).min(data.len());
                    feed(&srv, id, &data[off..end], false);
                    fed.fetch_add(end - off, std::sync::atomic::Ordering::Relaxed);
                    off = if end == data.len() { 0 } else { end };
                    std::thread::yield_now();
                }
                Vec::new()
            }));
        }
        for c in 0..3 {
            let (srv, stop) = (srv.clone(), stop.clone());
            hs.push(std::thread::spawn(move || {
                let mut s = HashMap::new();
                let mut lat = Vec::new();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let t = Instant::now();
                    client_frame(&srv, &format!("c{c}"), &mut s);
                    lat.push(t.elapsed());
                    std::thread::sleep(Duration::from_millis(8));
                }
                lat
            }));
        }
        let cmd = { let (srv, stop) = (srv.clone(), stop.clone()); std::thread::spawn(move || {
            let mut lat = Vec::new();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let t = Instant::now();
                let n = srv.lock().panes.len();
                assert!(n > 0);
                lat.push(t.elapsed());
                std::thread::sleep(Duration::from_millis(5));
            }
            lat
        }) };
        std::thread::sleep(Duration::from_secs(3));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut frames: Vec<Duration> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
        let mut cmds = cmd.join().unwrap();
        frames.sort(); cmds.sort();
        let pct = |v: &[Duration], q: f64| v.get(((v.len() as f64 * q) as usize).min(v.len().saturating_sub(1))).map(|d| d.as_micros()).unwrap_or(0);
        println!("concorrente: saida {:.1} MB/s, {} frames em 3s, frame p50 {} us p99 {} us, comando p50 {} us p99 {} us",
            fed.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1_048_576.0 / 3.0, frames.len(), pct(&frames, 0.5), pct(&frames, 0.99), pct(&cmds, 0.5), pct(&cmds, 0.99));
    }

    #[test]
    fn scope_children() {
        let lua = mlua::Lua::new();
        let t: mlua::Table = lua.load("return { api_scope = 'children' }").eval().unwrap();
        let m = Mux {
            panes: HashMap::new(), workspaces: vec![], next: 1, size: (10, 10), cell: (9.0, 18.0), clients: HashMap::new(),
            cfg: config::parse(&t),
            clipboard: (0, String::new()), events: vec![], event_seq: 0, inbox: Inbox::default(), convs: HashMap::new(), peers: Default::default(), loops: HashMap::new(), approvals: vec![], approval_seq: 0,
            secrets: vec![], recovered: 0, resurrect: false, light: false, history: vec![], budget_warned: false, ext: Default::default(), subs: 0, closed: Vec::new(), pip: None, changes: HashMap::new(),
        };
        assert!(check_scope(&m, Caller(Some(5)), "send", &json!({"pane": 9})).is_err());
        assert!(check_scope(&m, Caller(Some(5)), "read", &json!({"pane": 9})).is_ok());
        assert!(check_scope(&m, Caller(None), "kill-server", &json!({})).is_ok());
        assert!(check_scope(&m, Caller(Some(5)), "set-state", &json!({"state": "working"})).is_ok());
        assert!(check_scope(&m, Caller(Some(5)), "approve", &json!({"id": 1, "ok": true})).is_err());
        assert!(check_scope(&m, Caller(None), "approve", &json!({"id": 1, "ok": true})).is_ok());
    }
}

#[cfg(test)]
mod cwd_tests {
    #[test]
    fn cwd_absoluto() {
        let tmp = std::env::temp_dir();
        let t = tmp.to_string_lossy();
        assert!(super::cwd_local_ok(&t), "uma pasta que existe serve de cwd");
        assert!(!super::cwd_local_ok("/nao/existe/duck-teste"));
        if cfg!(windows) { assert!(!super::cwd_local_ok("/home")); }
    }
}
