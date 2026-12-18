//! Imagens no terminal: protocolo de graficos do kitty, sixel e o OSC 1337
//! do iTerm2 (imgcat).
//!
//! O parser (alacritty_terminal) nao conhece nenhum deles. Este filtro fica na
//! frente dele, por pane e com estado (uma imagem chega em muitos pedacos de
//! leitura do pty): separa as sequencias de imagem do resto, decodifica e
//! devolve uma `Piece::Place` no lugar. Quem chama (o `Vt`) entao escreve no
//! terminal o "espaco" da imagem: uma marca na primeira celula de cada linha
//! que a imagem ocupa e as quebras de linha que reservam a altura dela.
//!
//! A marca e um hyperlink (OSC 8) com uma chave secreta do pane. O terminal
//! carrega a marca junto com o texto: rolagem, historico cheio que descarta as
//! linhas mais velhas, `clear` (a imagem some junto), reflow no resize e tela
//! alternativa. O frame acha as marcas nas linhas visiveis e diz a janela onde
//! desenhar; os bytes da imagem vao separado, uma vez (`cmd image`).
//!
//! Limites: 64 MB por sequencia, 8192x8192 px por imagem, 256 MB e 200
//! imagens por pane (as mais velhas saem).

use base64::Engine;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

const MAX_SEQ: usize = 64 << 20;
const MAX_DIM: u32 = 8192;
const MAX_BYTES: usize = 256 << 20;
const MAX_IMAGES: usize = 200;

/// Imagem decodificada, guardada em PNG (o que vai para a janela).
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub png: Arc<Vec<u8>>,
}

/// Onde e como mostrar uma imagem (em celulas).
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
    /// Para onde o cursor vai depois: kitty e iTerm2 deixam na ultima linha,
    /// depois da imagem; sixel, no comeco da linha de baixo; `C=1` do kitty
    /// nao move.
    pub after: After,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum After { Right, NextLine, Stay }

#[derive(Debug, PartialEq)]
pub enum Piece { Text(Vec<u8>), Place(Place) }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind { Kitty, Sixel, Iterm }

enum St {
    Normal,
    /// Dentro de uma sequencia de imagem: junta ate o ST (ESC \) ou BEL.
    Capture(Kind),
}

pub struct Gfx {
    /// Chave das marcas deste pane: um app nao forja a marca de outra imagem.
    pub key: String,
    st: St,
    /// O que ainda nao foi examinado: o comeco de uma sequencia cortado no fim
    /// do ultimo pedaco ("ESC", "ESC P 0 ;"...) ou, na captura, um ESC final
    /// que pode ser o comeco do ST.
    pending: Vec<u8>,
    /// Corpo da sequencia em captura (cresce a cada pedaco, sem reexaminar).
    cap: Vec<u8>,
    /// Transmissao do kitty em pedacos (m=1): comando do primeiro + dados.
    chunk: Option<(HashMap<char, String>, Vec<u8>)>,
    pub images: HashMap<u32, Img>,
    order: VecDeque<u32>,
    bytes: usize,
    next: u32,
    /// Id do kitty (i=) -> id daqui.
    kitty_ids: HashMap<u32, u32>,
    /// Tamanho da celula em pixels (vem da janela).
    pub cell: (f32, f32),
    /// Respostas ao app (OK/erro do kitty) a escrever no pty.
    pub replies: Vec<u8>,
}

impl Default for Gfx {
    fn default() -> Self { Gfx::new() }
}

impl Gfx {
    pub fn new() -> Gfx {
        Gfx {
            key: crate::proto::random_hex(8), st: St::Normal, pending: Vec::new(), cap: Vec::new(), chunk: None,
            images: HashMap::new(), order: VecDeque::new(), bytes: 0, next: 1, kitty_ids: HashMap::new(),
            cell: (9.0, 18.0), replies: Vec::new(),
        }
    }

    /// Separa as imagens da saida. None = nada de imagem (nem pendente): quem
    /// chama passa `data` direto ao parser, sem copia.
    pub fn split(&mut self, data: &[u8]) -> Option<Vec<Piece>> {
        if matches!(self.st, St::Normal) && self.pending.is_empty() && !maybe_image(data) { return None; }
        let input: Vec<u8> = if self.pending.is_empty() { data.to_vec() } else {
            let mut v = std::mem::take(&mut self.pending);
            v.extend_from_slice(data);
            v
        };
        let mut out: Vec<Piece> = Vec::new();
        let mut text: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < input.len() {
            match self.st {
                St::Capture(kind) => {
                    // Fim: ST (ESC \) ou, no OSC, BEL.
                    let rest = &input[i..];
                    let end = rest.iter().enumerate().position(|(k, &b)| {
                        (b == 0x1b && rest.get(k + 1) == Some(&b'\\')) || (b == 0x07 && kind == Kind::Iterm)
                    });
                    match end {
                        Some(k) => {
                            self.cap.extend_from_slice(&rest[..k]);
                            i += k + if rest[k] == 0x07 { 1 } else { 2 };
                            self.st = St::Normal;
                            let body = std::mem::take(&mut self.cap);
                            if let Some(p) = self.finish(kind, &body) {
                                if !text.is_empty() { out.push(Piece::Text(std::mem::take(&mut text))); }
                                out.push(Piece::Place(p));
                            }
                        }
                        None => {
                            // ESC no fim pode ser o comeco do ST: fica para o proximo pedaco.
                            let keep = usize::from(rest.last() == Some(&0x1b));
                            self.cap.extend_from_slice(&rest[..rest.len() - keep]);
                            if keep == 1 { self.pending.push(0x1b); }
                            if self.cap.len() > MAX_SEQ {
                                // Grande demais: descarta e volta ao normal (o resto vira texto).
                                self.cap = Vec::new();
                                self.pending.clear();
                                self.st = St::Normal;
                                self.chunk = None;
                            }
                            i = input.len();
                        }
                    }
                }
                St::Normal => {
                    let rest = &input[i..];
                    let Some(k) = rest.iter().position(|&b| b == 0x1b) else { text.extend_from_slice(rest); break; };
                    text.extend_from_slice(&rest[..k]);
                    let seq = &rest[k..];
                    match start_of(seq) {
                        Start::Image(kind, len) => { self.st = St::Capture(kind); i += k + len; }
                        Start::Partial => { self.pending = seq.to_vec(); break; }
                        Start::Other => { text.push(0x1b); i += k + 1; }
                    }
                }
            }
        }
        if !text.is_empty() { out.push(Piece::Text(text)); }
        Some(out)
    }

    fn finish(&mut self, kind: Kind, body: &[u8]) -> Option<Place> {
        match kind {
            Kind::Kitty => self.kitty(body),
            Kind::Sixel => {
                let (w, h, rgba) = sixel_decode(body)?;
                let id = self.store(w, h, &rgba)?;
                Some(self.place(id, None, None, After::NextLine))
            }
            Kind::Iterm => self.iterm(body),
        }
    }

    /// Guarda RGBA como PNG; devolve o id.
    fn store(&mut self, w: u32, h: u32, rgba: &[u8]) -> Option<u32> {
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM || rgba.len() != (w * h * 4) as usize { return None; }
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(&mut png, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::Adaptive)
            .write_image(rgba, w, h, image::ExtendedColorType::Rgba8).ok()?;
        Some(self.keep(Img { w, h, png: Arc::new(png) }))
    }

    /// PNG/JPEG/GIF ja codificado: confere as dimensoes e guarda como PNG.
    fn store_encoded(&mut self, data: &[u8]) -> Option<u32> {
        let img = image::load_from_memory(data).ok()?;
        let (w, h) = (img.width(), img.height());
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM { return None; }
        let is_png = data.starts_with(b"\x89PNG");
        if is_png { return Some(self.keep(Img { w, h, png: Arc::new(data.to_vec()) })); }
        self.store(w, h, img.to_rgba8().as_raw())
    }

    fn keep(&mut self, img: Img) -> u32 {
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.bytes += img.png.len();
        self.images.insert(id, img);
        self.order.push_back(id);
        while self.order.len() > MAX_IMAGES || self.bytes > MAX_BYTES {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(o) = self.images.remove(&old) { self.bytes -= o.png.len(); }
            self.kitty_ids.retain(|_, v| *v != old);
        }
        id
    }

    /// Tamanho em celulas: pedido (cols/rows) ou o da imagem na celula atual.
    fn place(&self, id: u32, cols: Option<u32>, rows: Option<u32>, after: After) -> Place {
        let img = &self.images[&id];
        let (cw, ch) = (self.cell.0.max(1.0), self.cell.1.max(1.0));
        let (w, h) = (img.w as f32, img.h as f32);
        let (c, r) = match (cols, rows) {
            (Some(c), Some(r)) => (c as f32, r as f32),
            (Some(c), None) => (c as f32, (c as f32 * cw * h / w / ch).ceil()),
            (None, Some(r)) => ((r as f32 * ch * w / h / cw).ceil(), r as f32),
            (None, None) => ((w / cw).ceil(), (h / ch).ceil()),
        };
        Place { id, cols: c.clamp(1.0, 1000.0) as u16, rows: r.clamp(1.0, 1000.0) as u16, after }
    }

    /// Ajusta a largura ao que cabe na linha (mantendo a proporcao).
    pub fn fit(&self, p: &mut Place, room: u16) {
        if p.cols <= room || room == 0 { return; }
        let k = room as f32 / p.cols as f32;
        p.rows = ((p.rows as f32 * k).ceil() as u16).max(1);
        p.cols = room;
    }

    // ---------------------------------------------------------------- kitty

    fn kitty(&mut self, body: &[u8]) -> Option<Place> {
        // "G" ja foi consumido: "chave=valor,...;dados".
        let (ctrl, payload) = match body.iter().position(|&b| b == b';') {
            Some(k) => (&body[..k], &body[k + 1..]),
            None => (body, &b""[..]),
        };
        let mut c: HashMap<char, String> = HashMap::new();
        for kv in String::from_utf8_lossy(ctrl).split(',') {
            let mut it = kv.splitn(2, '=');
            if let (Some(k), Some(v)) = (it.next(), it.next()) {
                if let Some(ch) = k.chars().next().filter(|_| k.len() == 1) { c.insert(ch, v.to_string()); }
            }
        }
        let more = c.get(&'m').is_some_and(|v| v == "1");
        // Pedacos seguintes so trazem m= (e os dados): o comando e o do primeiro.
        if let Some((first, mut data)) = self.chunk.take() {
            data.extend_from_slice(payload);
            if data.len() > MAX_SEQ { return None; }
            if more { self.chunk = Some((first, data)); return None; }
            return self.kitty_run(first, data);
        }
        if more { self.chunk = Some((c, payload.to_vec())); return None; }
        self.kitty_run(c, payload.to_vec())
    }

    fn kitty_run(&mut self, c: HashMap<char, String>, payload: Vec<u8>) -> Option<Place> {
        let num = |k: char| c.get(&k).and_then(|v| v.parse::<u32>().ok());
        let action = c.get(&'a').map(String::as_str).unwrap_or("t");
        let quiet = num('q').unwrap_or(0);
        let kid = num('i');
        let reply = |s: &mut Gfx, msg: &str| {
            let ok = msg == "OK";
            if (ok && quiet >= 1) || quiet >= 2 { return; }
            if let Some(i) = kid {
                s.replies.extend_from_slice(format!("\x1b_Gi={i};{msg}\x1b\\").as_bytes());
            }
        };
        match action {
            // Consulta de suporte: decodifica sem guardar e responde.
            "q" => {
                let msg = match self.kitty_decode(&c, &payload) { Ok(_) => "OK".to_string(), Err(e) => e };
                reply(self, &msg);
                None
            }
            "t" | "T" => {
                let (w, h, rgba) = match self.kitty_decode(&c, &payload) {
                    Ok(v) => v,
                    Err(e) => { reply(self, &e); return None; }
                };
                let Some(id) = self.store(w, h, &rgba) else { reply(self, "ENOMEM:imagem grande demais"); return None };
                if let Some(k) = kid { self.kitty_ids.insert(k, id); }
                reply(self, "OK");
                if action == "t" { return None; }
                let after = if num('C') == Some(1) { After::Stay } else { After::Right };
                Some(self.place(id, num('c'), num('r'), after))
            }
            "p" => {
                let Some(id) = kid.and_then(|k| self.kitty_ids.get(&k).copied()).filter(|id| self.images.contains_key(id)) else {
                    reply(self, "ENOENT:imagem nao encontrada");
                    return None;
                };
                reply(self, "OK");
                let after = if num('C') == Some(1) { After::Stay } else { After::Right };
                Some(self.place(id, num('c'), num('r'), after))
            }
            "d" => {
                // a/A (todas) e i/I (pelo id); o resto apaga todas.
                match c.get(&'d').map(String::as_str).unwrap_or("a") {
                    "i" | "I" => if let Some(id) = kid.and_then(|k| self.kitty_ids.remove(&k)) { self.forget(id) },
                    _ => { let ids: Vec<u32> = self.images.keys().copied().collect(); for id in ids { self.forget(id); } self.kitty_ids.clear(); }
                }
                None
            }
            _ => None,
        }
    }

    fn forget(&mut self, id: u32) {
        if let Some(o) = self.images.remove(&id) { self.bytes -= o.png.len(); }
        self.order.retain(|x| *x != id);
    }

    /// (largura, altura, RGBA) dos dados de um comando de transmissao.
    fn kitty_decode(&self, c: &HashMap<char, String>, payload: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
        let num = |k: char| c.get(&k).and_then(|v| v.parse::<u32>().ok());
        let raw = base64::engine::general_purpose::STANDARD.decode(strip_ws(payload)).map_err(|_| "EINVAL:base64".to_string())?;
        let data = match c.get(&'t').map(String::as_str).unwrap_or("d") {
            "d" => raw,
            // Arquivo local: o caminho vem em base64. Quem pede pode ser um
            // programa num servidor remoto (ssh dentro do pane): qualquer falha da
            // o mesmo erro (nao revela se o arquivo existe) e so le imagem.
            "f" | "t" => {
                let bytes = read_image_file(&raw).ok_or_else(|| "EBADF:arquivo".to_string())?;
                // Temporario (t=t): apagado depois de lido, como manda o protocolo,
                // se for mesmo um temporario do protocolo.
                let path = String::from_utf8_lossy(&raw).to_string();
                let p = std::path::Path::new(&path);
                if c.get(&'t').is_some_and(|t| t == "t") && path.contains("tty-graphics-protocol") && p.starts_with(std::env::temp_dir()) {
                    let _ = std::fs::remove_file(p);
                }
                bytes
            }
            _ => return Err("EINVAL:transmissao nao suportada (use t=d ou t=f)".into()),
        };
        let data = if c.get(&'o').is_some_and(|o| o == "z") {
            use std::io::Read;
            let mut out = Vec::new();
            flate2::read::ZlibDecoder::new(&data[..]).take(MAX_SEQ as u64 + 1).read_to_end(&mut out).map_err(|_| "EINVAL:zlib".to_string())?;
            if out.len() > MAX_SEQ { return Err("ENOMEM:grande demais".into()); }
            out
        } else { data };
        match num('f').unwrap_or(32) {
            100 => {
                let img = image::load_from_memory(&data).map_err(|_| "EINVAL:png".to_string())?;
                let (w, h) = (img.width(), img.height());
                if w > MAX_DIM || h > MAX_DIM { return Err("ENOMEM:grande demais".into()); }
                Ok((w, h, img.to_rgba8().into_raw()))
            }
            f @ (24 | 32) => {
                let (w, h) = (num('s').unwrap_or(0), num('v').unwrap_or(0));
                if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM { return Err("EINVAL:tamanho".into()); }
                let bpp = (f / 8) as usize;
                if data.len() < w as usize * h as usize * bpp { return Err("ENODATA:dados curtos".into()); }
                let rgba = if f == 32 { data[..(w * h * 4) as usize].to_vec() } else {
                    data[..(w * h * 3) as usize].chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect()
                };
                Ok((w, h, rgba))
            }
            _ => Err("EINVAL:formato".into()),
        }
    }

    // --------------------------------------------------------------- iTerm2

    fn iterm(&mut self, body: &[u8]) -> Option<Place> {
        // "1337;File=" ja consumido: "chave=valor;...:base64".
        let colon = body.iter().position(|&b| b == b':')?;
        let args = String::from_utf8_lossy(&body[..colon]).to_string();
        let mut inline = false;
        let (mut cols, mut rows) = (None, None);
        for kv in args.split(';') {
            let mut it = kv.splitn(2, '=');
            let (k, v) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            match k {
                "inline" => inline = v == "1",
                "width" => cols = self.iterm_len(v, true),
                "height" => rows = self.iterm_len(v, false),
                _ => {}
            }
        }
        // Sem inline=1 e download de arquivo: nao mostra (nem salva) nada.
        if !inline { return None; }
        let data = base64::engine::general_purpose::STANDARD.decode(strip_ws(&body[colon + 1..])).ok()?;
        let id = self.store_encoded(&data)?;
        Some(self.place(id, cols, rows, After::Right))
    }

    /// "N" (celulas), "Npx", "N%" (nao suportado: automatico) ou "auto".
    fn iterm_len(&self, v: &str, horiz: bool) -> Option<u32> {
        let cell = if horiz { self.cell.0 } else { self.cell.1 }.max(1.0);
        if let Some(px) = v.strip_suffix("px") { return px.parse::<f32>().ok().map(|p| (p / cell).ceil().max(1.0) as u32); }
        v.parse::<u32>().ok().filter(|n| *n > 0)
    }

    /// Texto que reserva o espaco da imagem na grade e deixa as marcas: na
    /// primeira celula de cada linha, um espaco com o hyperlink da marca.
    pub fn place_seq(&self, p: &Place, col0: usize) -> String {
        let mut s = String::new();
        for r in 0..p.rows {
            if r > 0 {
                s.push_str("\r\n");
                if col0 > 0 { s.push_str(&format!("\x1b[{col0}C")); }
            }
            s.push_str(&format!("\x1b]8;id=duckimg{}r{r};{}\x1b\\ \x1b]8;;\x1b\\", p.id, self.marker(p, r)));
        }
        match p.after {
            // Ja esta depois da primeira celula da ultima linha: anda o resto.
            After::Right => if p.cols > 1 { s.push_str(&format!("\x1b[{}C", p.cols - 1)); },
            After::NextLine => s.push_str("\r\n"),
            // Volta para onde estava (linha e coluna do comeco).
            After::Stay => {
                if p.rows > 1 { s.push_str(&format!("\x1b[{}A", p.rows - 1)); }
                s.push_str("\r");
                if col0 > 0 { s.push_str(&format!("\x1b[{col0}C")); }
            }
        }
        s
    }

    /// Marca da linha `row` de uma colocacao: chave, imagem, linha e tamanho
    /// (a mesma imagem pode estar em varios lugares, com tamanhos diferentes).
    pub fn marker(&self, p: &Place, row: u16) -> String { format!("duckimg:{}:{}:{row}:{}:{}", self.key, p.id, p.cols, p.rows) }

    /// (id, linha da imagem, colunas, linhas) de uma marca deste pane.
    pub fn parse_marker(&self, uri: &str) -> Option<(u32, u16, u16, u16)> {
        let rest = uri.strip_prefix("duckimg:")?.strip_prefix(self.key.as_str())?.strip_prefix(':')?;
        let mut it = rest.split(':').map(|x| x.parse::<u32>().ok());
        let (id, row, cols, rows) = (it.next()??, it.next()??, it.next()??, it.next()??);
        if it.next().is_some() || row >= rows { return None; }
        Some((id, row as u16, cols.min(1000) as u16, rows.min(1000) as u16))
    }
}

/// Le um arquivo pedido pelo kitty (t=f/t=t): arquivo comum, fora de
/// /proc, /sys e /dev, ate MAX_SEQ e que comeca como PNG, JPEG ou GIF.
fn read_image_file(raw: &[u8]) -> Option<Vec<u8>> {
    let path = std::str::from_utf8(raw).ok()?;
    let p = std::path::Path::new(path);
    if !p.is_absolute() || ["/proc", "/sys", "/dev"].iter().any(|d| p.starts_with(d)) { return None; }
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SEQ { return None; }
    use std::io::Read;
    let mut f = std::fs::File::open(p).ok()?;
    let mut head = [0u8; 8];
    f.read_exact(&mut head).ok()?;
    let image = head.starts_with(b"\x89PNG") || head.starts_with(&[0xff, 0xd8, 0xff]) || head.starts_with(b"GIF8");
    if !image { return None; }
    let mut out = head.to_vec();
    f.read_to_end(&mut out).ok()?;
    Some(out)
}

/// Toda marca de imagem comeca assim (de qualquer pane): nao vira link na tela.
pub fn is_marker(uri: &str) -> bool { uri.starts_with("duckimg:") }

/// Pode ter imagem neste pedaco? Barato: so procura os comecos possiveis.
/// Pode ter imagem? Busca vetorizada (memmem) pelo comeco de cada protocolo,
/// sem parar em cada ESC (cor tem um a cada poucos bytes); titulo, OSC 7/133
/// e cores seguem pelo caminho rapido. No fim, um comeco cortado (o resto vem
/// na proxima leitura) tambem conta.
fn maybe_image(data: &[u8]) -> bool {
    use memchr::memmem::Finder;
    use std::sync::OnceLock;
    static KITTY: OnceLock<Finder<'static>> = OnceLock::new();
    static ITERM: OnceLock<Finder<'static>> = OnceLock::new();
    static DCS: OnceLock<Finder<'static>> = OnceLock::new();
    if KITTY.get_or_init(|| Finder::new(b"\x1b_G")).find(data).is_some() { return true; }
    if ITERM.get_or_init(|| Finder::new(b"\x1b]1337;File=")).find(data).is_some() { return true; }
    if DCS.get_or_init(|| Finder::new(b"\x1bP")).find_iter(data).any(|i| !matches!(start_of(&data[i..]), Start::Other)) { return true; }
    let tail = data.len().saturating_sub(16);
    memchr::memchr_iter(0x1b, &data[tail..]).any(|i| matches!(start_of(&data[tail + i..]), Start::Partial))
}

enum Start { Image(Kind, usize), Partial, Other }

/// `seq` comeca com ESC: e o inicio de uma imagem (e de quantos bytes),
/// precisa de mais bytes para saber, ou e outra coisa?
fn start_of(seq: &[u8]) -> Start {
    let Some(&b1) = seq.get(1) else { return Start::Partial };
    match b1 {
        b'_' => match seq.get(2) {
            None => Start::Partial,
            Some(b'G') => Start::Image(Kind::Kitty, 3),
            _ => Start::Other,
        },
        b']' => {
            const P: &[u8] = b"\x1b]1337;File=";
            let n = seq.len().min(P.len());
            if seq[..n] != P[..n] { Start::Other } else if n < P.len() { Start::Partial } else { Start::Image(Kind::Iterm, P.len()) }
        }
        b'P' => {
            // DCS: parametros [0-9;] e o final; sixel termina em 'q'.
            for (k, &b) in seq.iter().enumerate().skip(2) {
                match b {
                    b'0'..=b'9' | b';' => continue,
                    b'q' => return Start::Image(Kind::Sixel, k + 1),
                    _ => return Start::Other,
                }
            }
            if seq.len() > 32 { Start::Other } else { Start::Partial }
        }
        _ => Start::Other,
    }
}

fn strip_ws(b: &[u8]) -> Vec<u8> { b.iter().copied().filter(|c| !c.is_ascii_whitespace()).collect() }

// ------------------------------------------------------------------- sixel

/// Decodifica dados sixel (sem o "ESC P ... q" e sem o ST): (w, h, RGBA).
pub fn sixel_decode(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut pal: Vec<[u8; 4]> = VT340.iter().map(|&(r, g, b)| [pct(r), pct(g), pct(b), 255]).collect();
    pal.resize(256, [0, 0, 0, 255]);
    let (mut w, mut h) = (0usize, 0usize);
    let mut px: Vec<[u8; 4]> = Vec::new();
    let mut stride = 0usize;
    let (mut x, mut y) = (0usize, 0usize);
    let mut color = 0usize;
    let mut i = 0;
    let num = |data: &[u8], i: &mut usize| -> Vec<u32> {
        let mut v = vec![0u32];
        while *i < data.len() {
            match data[*i] {
                c @ b'0'..=b'9' => { let l = v.last_mut().unwrap(); *l = l.saturating_mul(10).saturating_add((c - b'0') as u32); }
                b';' => v.push(0),
                _ => break,
            }
            *i += 1;
        }
        v
    };
    // Garante a area ate (nx, ny) exclusivo, crescendo o quadro.
    let grow = |px: &mut Vec<[u8; 4]>, stride: &mut usize, w: &mut usize, h: &mut usize, nx: usize, ny: usize| -> bool {
        if nx > MAX_DIM as usize || ny > MAX_DIM as usize { return false; }
        if nx > *stride || ny > *h {
            let ns = nx.max(*stride).next_power_of_two().min(MAX_DIM as usize).max(nx);
            let nh = ny.max(*h);
            let mut np = vec![[0u8; 4]; ns * nh];
            for row in 0..*h { np[row * ns..row * ns + *stride].copy_from_slice(&px[row * *stride..row * *stride + *stride]); }
            *px = np;
            *stride = ns;
            *h = nh;
        }
        *w = (*w).max(nx);
        true
    };
    let mut repeat = 1usize;
    while i < data.len() {
        let c = data[i];
        match c {
            b'"' => {
                // Raster: Pan;Pad;Ph;Pv (Ph x Pv e o tamanho declarado).
                i += 1;
                let v = num(data, &mut i);
                if let (Some(&pw), Some(&ph)) = (v.get(2), v.get(3)) {
                    if pw > 0 && ph > 0 && !grow(&mut px, &mut stride, &mut w, &mut h, pw as usize, ph as usize) { return None; }
                }
                continue;
            }
            b'#' => {
                i += 1;
                let v = num(data, &mut i);
                color = (v[0] as usize).min(255);
                if v.len() >= 5 {
                    let (a, b, cc) = (v[2], v[3], v[4]);
                    pal[color] = match v[1] {
                        1 => { let (r, g, bl) = hls(a, b, cc); [r, g, bl, 255] }
                        _ => [pct(a.min(100) as u8), pct(b.min(100) as u8), pct(cc.min(100) as u8), 255],
                    };
                }
                continue;
            }
            b'!' => {
                i += 1;
                let v = num(data, &mut i);
                repeat = (v[0] as usize).clamp(1, MAX_DIM as usize);
                continue;
            }
            b'$' => x = 0,
            b'-' => { x = 0; y += 6; }
            b'?'..=b'~' => {
                let bits = c - b'?';
                let n = repeat;
                repeat = 1;
                if bits != 0 || x + n > w {
                    if !grow(&mut px, &mut stride, &mut w, &mut h, x + n, y + 6) { return None; }
                }
                if bits != 0 {
                    for b in 0..6 {
                        if bits & (1 << b) != 0 {
                            let row = (y + b) * stride;
                            for k in 0..n { px[row + x + k] = pal[color]; }
                        }
                    }
                }
                x += n;
            }
            _ => {}
        }
        i += 1;
    }
    if w == 0 || h == 0 { return None; }
    let mut out = Vec::with_capacity(w * h * 4);
    for row in 0..h { for col in 0..w { out.extend_from_slice(&px[row * stride + col]); } }
    Some((w as u32, h as u32, out))
}

fn pct(v: u8) -> u8 { ((v as u32 * 255 + 50) / 100) as u8 }

/// HLS do sixel (H 0-360, L e S 0-100; o azul fica em 0 graus) para RGB.
fn hls(h: u32, l: u32, s: u32) -> (u8, u8, u8) {
    let (h, l, s) = (((h + 240) % 360) as f32 / 360.0, l.min(100) as f32 / 100.0, s.min(100) as f32 / 100.0);
    if s == 0.0 { let v = (l * 255.0).round() as u8; return (v, v, v); }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |t: f32| {
        let t = if t < 0.0 { t + 1.0 } else if t > 1.0 { t - 1.0 } else { t };
        let v = if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t } else if t < 0.5 { q } else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 } else { p };
        (v * 255.0).round() as u8
    };
    (f(h + 1.0 / 3.0), f(h), f(h - 1.0 / 3.0))
}

/// Paleta padrao do VT340 (em %).
const VT340: [(u8, u8, u8); 16] = [
    (0, 0, 0), (20, 20, 80), (80, 13, 13), (20, 80, 20), (80, 20, 80), (20, 80, 80), (80, 80, 20), (53, 53, 53),
    (26, 26, 26), (33, 33, 60), (60, 26, 26), (33, 60, 33), (60, 33, 60), (33, 60, 60), (60, 60, 33), (80, 80, 80),
];

use image::ImageEncoder;

#[cfg(test)]
mod tests {
    use super::*;

    fn png_1x1() -> Vec<u8> {
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out).write_image(&[255, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8).unwrap();
        out
    }

    fn b64(b: &[u8]) -> String { base64::engine::general_purpose::STANDARD.encode(b) }

    fn places(v: &[Piece]) -> Vec<&Place> { v.iter().filter_map(|p| if let Piece::Place(p) = p { Some(p) } else { None }).collect() }
    /// `split`, com None (caminho rapido) virando o texto inteiro intacto.
    fn run(g: &mut Gfx, d: &[u8]) -> Vec<Piece> { g.split(d).unwrap_or_else(|| vec![Piece::Text(d.to_vec())]) }

    fn text(v: &[Piece]) -> Vec<u8> { v.iter().flat_map(|p| if let Piece::Text(t) = p { t.clone() } else { vec![] }).collect() }

    #[test]
    fn sem_imagem_nao_copia() {
        let mut g = Gfx::new();
        assert!(g.split(b"\x1b[31mvermelho\x1b[0m\r\n").is_none());
        // Titulo, cwd (OSC 7) e marcas de prompt (OSC 133) tambem seguem direto.
        assert!(g.split(b"\x1b]0;titulo\x07\x1b]7;file:///tmp\x07\x1b]133;A\x07$ ").is_none());
        assert!(g.split(b"\x1bP1$qm\x1b\\").is_none());
        // Comeco de imagem cortado no fim: tem que ir pelo filtro.
        assert!(g.split(b"abc\x1b_").is_some());
    }

    #[test]
    fn outras_sequencias_passam_intactas() {
        let mut g = Gfx::new();
        let s = b"a\x1b]0;titulo\x07b\x1b]1337;SetUserVar=x=eQ==\x07c\x1bP1$qm\x1b\\d\x1b_Xoutro\x1b\\e";
        let out = run(&mut g, s);
        assert_eq!(text(&out), s.to_vec());
        assert!(places(&out).is_empty());
    }

    #[test]
    fn kitty_png_em_um_pedaco() {
        let mut g = Gfx::new();
        g.cell = (10.0, 20.0);
        let s = format!("antes\x1b_Ga=T,f=100,i=7;{}\x1b\\depois", b64(&png_1x1()));
        let out = g.split(s.as_bytes()).unwrap();
        assert_eq!(text(&out), b"antesdepois".to_vec());
        let p = places(&out);
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].cols, p[0].rows, p[0].after), (1, 1, After::Right));
        assert_eq!(g.replies, b"\x1b_Gi=7;OK\x1b\\".to_vec());
        assert_eq!(g.images[&p[0].id].w, 1);
    }

    #[test]
    fn kitty_cortado_em_pedacos_de_leitura_e_m1() {
        let mut g = Gfx::new();
        let data = b64(&[10u8, 20, 30, 40, 50, 60]); // RGB 2x1
        let (a, b) = data.split_at(3);
        let s = format!("x\x1b_Ga=T,f=24,s=2,v=1,m=1,q=2;{a}\x1b\\\x1b_Gm=0;{b}\x1b\\y");
        let bytes = s.as_bytes();
        // Corta em todos os pontos possiveis: o resultado tem que ser o mesmo.
        for cut in 1..bytes.len() {
            let mut g2 = Gfx::new();
            let mut out = g2.split(&bytes[..cut]).unwrap_or_else(|| vec![Piece::Text(bytes[..cut].to_vec())]);
            out.extend(g2.split(&bytes[cut..]).unwrap_or_else(|| vec![Piece::Text(bytes[cut..].to_vec())]));
            assert_eq!(text(&out), b"xy".to_vec(), "corte em {cut}");
            assert_eq!(places(&out).len(), 1, "corte em {cut}");
            assert!(g2.replies.is_empty());
        }
        let out = g.split(bytes).unwrap();
        let id = places(&out)[0].id;
        assert_eq!((g.images[&id].w, g.images[&id].h), (2, 1));
    }

    #[test]
    fn kitty_consulta_e_colocar_por_id() {
        let mut g = Gfx::new();
        g.split(b"\x1b_Ga=q,i=31,s=1,v=1,f=24;AAAA\x1b\\");
        assert_eq!(g.replies, b"\x1b_Gi=31;OK\x1b\\".to_vec());
        g.replies.clear();
        assert!(places(&g.split(format!("\x1b_Ga=t,f=100,i=5,q=1;{}\x1b\\", b64(&png_1x1())).as_bytes()).unwrap()).is_empty());
        assert!(g.replies.is_empty());
        let out = g.split(b"\x1b_Ga=p,i=5,c=4,r=2,C=1\x1b\\").unwrap();
        let p = places(&out);
        assert_eq!((p[0].cols, p[0].rows, p[0].after), (4, 2, After::Stay));
        g.split(b"\x1b_Ga=p,i=99\x1b\\");
        assert!(String::from_utf8_lossy(&g.replies).contains("i=99;ENOENT"));
        g.split(b"\x1b_Ga=d,d=i,i=5\x1b\\");
        assert!(g.images.is_empty());
    }

    #[test]
    fn kitty_zlib() {
        use std::io::Write;
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&[1, 2, 3, 255]).unwrap();
        let mut g = Gfx::new();
        let out = g.split(format!("\x1b_Ga=T,f=32,s=1,v=1,o=z;{}\x1b\\", b64(&z.finish().unwrap())).as_bytes()).unwrap();
        assert_eq!(places(&out).len(), 1);
    }

    #[test]
    fn kitty_arquivo_temporario_e_apagado() {
        let dir = std::env::temp_dir().join(format!("tty-graphics-protocol-duck-{}", std::process::id()));
        std::fs::write(&dir, png_1x1()).unwrap();
        let mut g = Gfx::new();
        let out = g.split(format!("\x1b_Ga=T,f=100,t=t;{}\x1b\\", b64(dir.to_string_lossy().as_bytes())).as_bytes()).unwrap();
        assert_eq!(places(&out).len(), 1);
        assert!(!dir.exists());
    }

    #[test]
    fn arquivo_que_nao_e_imagem_nao_revela_nada() {
        let f = std::env::temp_dir().join(format!("duck-gfx-nao-imagem-{}", std::process::id()));
        std::fs::write(&f, b"segredo segredo").unwrap();
        let mut g = Gfx::new();
        for path in [f.to_string_lossy().to_string(), "/nao/existe".into(), "/proc/self/environ".into(), "relativo.png".into()] {
            g.replies.clear();
            g.split(format!("\x1b_Ga=T,f=100,t=f,i=1;{}\x1b\\", b64(path.as_bytes())).as_bytes());
            assert_eq!(g.replies, b"\x1b_Gi=1;EBADF:arquivo\x1b\\".to_vec(), "{path}");
        }
        assert!(g.images.is_empty());
        let _ = std::fs::remove_file(f);
    }

    #[test]
    fn erro_responde_com_o_id() {
        let mut g = Gfx::new();
        g.split(b"\x1b_Ga=T,f=32,s=0,v=0,i=3;AAAA\x1b\\");
        assert!(String::from_utf8_lossy(&g.replies).starts_with("\x1b_Gi=3;EINVAL"));
    }

    #[test]
    fn iterm_inline() {
        let mut g = Gfx::new();
        let s = format!("\x1b]1337;File=name=eC5wbmc=;size=10;width=3;inline=1:{}\x07fim", b64(&png_1x1()));
        let out = g.split(s.as_bytes()).unwrap();
        assert_eq!(text(&out), b"fim".to_vec());
        assert_eq!(places(&out)[0].cols, 3);
        // Sem inline: nada aparece.
        let out = g.split(format!("\x1b]1337;File=name=eA==:{}\x07", b64(&png_1x1())).as_bytes()).unwrap();
        assert!(places(&out).is_empty());
    }

    #[test]
    fn sixel_simples() {
        // Cor 1 = vermelho; "~" = 6 pixels; "!3~" = 3 colunas; "-" = proxima faixa.
        let mut g = Gfx::new();
        g.cell = (1.0, 6.0);
        let out = g.split(b"\x1bPq#1;2;100;0;0#1!3~-~\x1b\\ok").unwrap();
        assert_eq!(text(&out), b"ok".to_vec());
        let p = places(&out)[0].clone();
        let img = &g.images[&p.id];
        assert_eq!((img.w, img.h), (3, 12));
        assert_eq!(p.after, After::NextLine);
        let px = image::load_from_memory(&img.png).unwrap().to_rgba8();
        assert_eq!(px.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(px.get_pixel(1, 6).0, [0, 0, 0, 0]);
        assert_eq!(px.get_pixel(0, 11).0, [255, 0, 0, 255]);
    }

    #[test]
    fn dcs_que_nao_e_sixel_passa() {
        let mut g = Gfx::new();
        let out = run(&mut g, b"\x1bP1;2|abc\x1b\\");
        assert_eq!(text(&out), b"\x1bP1;2|abc\x1b\\".to_vec());
    }

    #[test]
    fn esc_no_fim_espera_o_proximo_pedaco() {
        let mut g = Gfx::new();
        let a = g.split(b"abc\x1b").unwrap();
        assert_eq!(text(&a), b"abc".to_vec());
        let b = g.split(b"[0m").unwrap();
        assert_eq!(text(&b), b"\x1b[0m".to_vec());
    }

    #[test]
    fn marca_e_sequencia_de_espaco() {
        let g = Gfx::new();
        let p = Place { id: 4, cols: 3, rows: 2, after: After::Right };
        let s = g.place_seq(&p, 5);
        assert_eq!(s.matches(&g.marker(&p, 0)).count(), 1);
        assert_eq!(s.matches(&g.marker(&p, 1)).count(), 1);
        assert!(s.contains("\r\n\x1b[5C"));
        assert!(s.ends_with("\x1b[2C"));
        assert_eq!(g.parse_marker(&g.marker(&p, 1)), Some((4, 1, 3, 2)));
        assert_eq!(g.parse_marker("duckimg:outrachave:4:1:3:2"), None);
        assert_eq!(g.parse_marker(&format!("duckimg:{}:4:2:3:2", g.key)), None);
        assert!(is_marker(&g.marker(&p, 0)));
    }

    #[test]
    fn limite_de_imagens() {
        let mut g = Gfx::new();
        for _ in 0..MAX_IMAGES + 5 { g.store(1, 1, &[0, 0, 0, 255]).unwrap(); }
        assert_eq!(g.images.len(), MAX_IMAGES);
    }

    #[test]
    fn largura_ajustada_ao_que_cabe() {
        let g = Gfx::new();
        let mut p = Place { id: 1, cols: 100, rows: 50, after: After::Right };
        g.fit(&mut p, 50);
        assert_eq!((p.cols, p.rows), (50, 25));
    }
}
