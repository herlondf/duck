//! Relay: liga dois Ducks que nao se alcancam direto (redes diferentes, NAT).
//!
//! `duck relay --listen 0.0.0.0:7879 [--secret S]` roda num computador que os
//! dois alcancam (um VPS, por exemplo). Ele so emenda conexoes TCP: o canal
//! Noise vai de ponta a ponta por dentro, entao o relay nao le nem altera
//! nada (alterar quebra a autenticacao do Noise).
//!
//! Protocolo (uma linha JSON por conexao, depois bytes crus):
//! - `{"register": chave, "secret"}`: conexao de controle de um Duck. O relay
//!   manda `{"incoming": id}` quando alguem quer falar com essa chave e
//!   `{}` de tempos em tempos (se a escrita falha, o registro sai).
//! - `{"dial": chave, "secret"}`: quem quer falar. Espera o outro aceitar.
//! - `{"accept": id, "secret"}`: o Duck registrado abre esta conexao para o
//!   pedido `id`; o relay responde `{"ok":true}` aos dois e emenda.
//!
//! - `{"push": [tokens], "secret", "data": {...}}`: o Duck pede um push do
//!   FCM para os celulares (so dados, sem texto; ver docs/MOBILE.md). Precisa
//!   de `--fcm-credentials` (conta de servico do Firebase); 30 por minuto por
//!   segredo. Responde `{"ok":true,"sent":n}` ou o erro.
//!
//! Celulares nao recebem o segredo do relay: cada um tem um token so dele.
//! O Duck manda ao relay o SHA-256 dos tokens validos (`"tokens"` no
//! `register` e depois `{"tokens": [...]}` na conexao de controle quando a
//! lista muda) e o celular disca com `{"dial": chave, "token": T}`. Revogar o
//! celular tira o token da lista: ele nao chega mais nem ao Duck.
//!
//! Quem erra o segredo ou o token muitas vezes (10 em 10 min) fica 15 min
//! bloqueado por IP (`rate_limited`).
//!
//! Registrar a chave de outro so faz as conexoes para ele falharem (sem a
//! chave privada o handshake nao fecha): o pior caso e negar servico.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Le uma linha byte a byte (sem buffer: o que vem depois e do Noise).
pub fn read_line(s: &mut TcpStream) -> Result<String, String> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(0) => return Err("conexao fechada".into()),
            Ok(_) if b[0] == b'\n' => break,
            Ok(_) => { out.push(b[0]); if out.len() > 4096 { return Err("linha grande demais".into()); } }
            Err(e) => return Err(e.to_string()),
        }
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

fn send_line(s: &mut TcpStream, v: &Value) -> Result<(), String> {
    s.write_all(format!("{v}\n").as_bytes()).map_err(|e| e.to_string())
}

fn connect(addr: &str) -> Result<TcpStream, String> {
    let sa = addr.to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("endereco do relay invalido")?;
    TcpStream::connect_timeout(&sa, Duration::from_secs(5)).map_err(|e| format!("relay {addr}: {e}"))
}

/// SHA-256 em hexa (o relay guarda so isto dos tokens dos celulares).
pub fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Comparacao em tempo constante (segredo e token).
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Pede ao relay uma conexao com o Duck da chave `key`. Devolve o TCP ja
/// emendado: o handshake Noise vai por ele.
pub fn dial(relay: &str, secret: &str, key: &str) -> Result<TcpStream, String> {
    dial_with(relay, &json!({"dial": key, "secret": secret}))
}

/// Como o celular disca: com o token dele, sem o segredo do relay.
pub fn dial_token(relay: &str, token: &str, key: &str) -> Result<TcpStream, String> {
    dial_with(relay, &json!({"dial": key, "token": token}))
}

fn dial_with(relay: &str, line: &Value) -> Result<TcpStream, String> {
    let mut s = connect(relay)?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    send_line(&mut s, line)?;
    let v: Value = serde_json::from_str(&read_line(&mut s)?).map_err(|e| e.to_string())?;
    if v["ok"].as_bool() != Some(true) { return Err(format!("relay: {}", v["error"].as_str().unwrap_or("recusou"))); }
    let _ = s.set_read_timeout(None);
    Ok(s)
}

/// Pede ao relay um push para os celulares (tokens do FCM).
pub fn push(relay: &str, secret: &str, tokens: &[String], data: &Value) -> Result<Value, String> {
    let mut s = connect(relay)?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    send_line(&mut s, &json!({"push": tokens, "secret": secret, "data": data}))?;
    let v: Value = serde_json::from_str(&read_line(&mut s)?).map_err(|e| e.to_string())?;
    if v["ok"].as_bool() != Some(true) { return Err(format!("relay: {}", v["error"].as_str().unwrap_or("recusou"))); }
    Ok(v)
}

/// Mantem este Duck registrado no relay e entrega cada conexao que chega
/// para `handle` (a mesma rotina das conexoes diretas). Volta a conectar
/// sozinho; `status` guarda o estado para o painel.
/// Hashes dos tokens de discagem validos agora (celulares e convites abertos).
pub type Tokens = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub fn client_loop(relay: String, secret: String, key: String, status: Arc<Mutex<String>>, handle: Arc<dyn Fn(TcpStream) + Send + Sync>, tokens: Tokens) {
    let mut wait = Duration::from_secs(2);
    loop {
        let r = (|| -> Result<(), String> {
            let mut s = connect(&relay)?;
            let mut sent = tokens();
            send_line(&mut s, &json!({"register": key, "secret": secret, "tokens": sent}))?;
            let _ = s.set_read_timeout(Some(Duration::from_secs(90)));
            let v: Value = serde_json::from_str(&read_line(&mut s)?).map_err(|e| e.to_string())?;
            if v["ok"].as_bool() != Some(true) { return Err(v["error"].as_str().unwrap_or("recusou").to_string()); }
            *status.lock().unwrap() = format!("conectado ao relay {relay}");
            crate::proto::log(&format!("relay: registrado em {relay}"));
            loop {
                let v: Value = serde_json::from_str(&read_line(&mut s)?).map_err(|e| e.to_string())?;
                // A cada linha (batimento a cada 30 s): a lista mudou, manda.
                let now = tokens();
                if now != sent { send_line(&mut s, &json!({"tokens": now}))?; sent = now; }
                let Some(id) = v["incoming"].as_str().map(String::from) else { continue };
                let (relay, secret, handle) = (relay.clone(), secret.clone(), handle.clone());
                std::thread::spawn(move || {
                    let r = (|| -> Result<TcpStream, String> {
                        let mut c = connect(&relay)?;
                        let _ = c.set_read_timeout(Some(Duration::from_secs(15)));
                        send_line(&mut c, &json!({"accept": id, "secret": secret}))?;
                        let v: Value = serde_json::from_str(&read_line(&mut c)?).map_err(|e| e.to_string())?;
                        if v["ok"].as_bool() != Some(true) { return Err(v["error"].as_str().unwrap_or("recusou").to_string()); }
                        Ok(c)
                    })();
                    match r { Ok(c) => handle(c), Err(e) => crate::proto::log(&format!("relay: aceitar {id}: {e}")) }
                });
            }
        })();
        let e = r.err().unwrap_or_default();
        *status.lock().unwrap() = format!("sem relay ({e})");
        crate::proto::log(&format!("relay: {relay}: {e}; tento de novo em {}s", wait.as_secs()));
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_secs(60));
    }
}

#[derive(Default)]
struct Hub {
    /// chave -> conexao de controle
    regs: HashMap<String, TcpStream>,
    /// id -> conexao de quem discou (esperando o aceite)
    waiting: HashMap<String, (TcpStream, Instant)>,
    /// segredo -> pushes do ultimo minuto.
    pushes: HashMap<String, VecDeque<Instant>>,
    /// chave -> SHA-256 dos tokens de discagem dos celulares dela.
    tokens: HashMap<String, HashSet<String>>,
    /// IP -> erros de segredo/token recentes.
    fails: HashMap<IpAddr, VecDeque<Instant>>,
}

/// Erros de autenticacao por IP: FAILS_MAX dentro de FAILS_WINDOW bloqueiam
/// aquele IP ate o mais antigo sair da janela (ate 15 min).
const FAILS_MAX: usize = 10;
const FAILS_WINDOW: Duration = Duration::from_secs(15 * 60);

/// Ate 256 hashes validos (64 hexas) de uma lista JSON.
fn parse_tokens(v: &Value) -> HashSet<String> {
    v.as_array().into_iter().flatten().filter_map(|t| t.as_str())
        .filter(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit())).take(256).map(|t| t.to_lowercase()).collect()
}

impl Hub {
    fn recent_fails(&mut self, ip: IpAddr, now: Instant) -> usize {
        let Some(q) = self.fails.get_mut(&ip) else { return 0 };
        while q.front().is_some_and(|t| now.duration_since(*t) >= FAILS_WINDOW) { q.pop_front(); }
        q.len()
    }
    fn blocked(&mut self, ip: IpAddr, now: Instant) -> bool { self.recent_fails(ip, now) >= FAILS_MAX }
    fn fail(&mut self, ip: IpAddr, now: Instant) {
        self.recent_fails(ip, now);
        let q = self.fails.entry(ip).or_default();
        if q.len() < FAILS_MAX * 2 { q.push_back(now); }
    }
}

/// Pushes por minuto por segredo.
const PUSH_PER_MIN: usize = 30;

/// Limite de janela deslizante: true se ainda cabe (e conta este).
fn allow(q: &mut VecDeque<Instant>, now: Instant, max: usize, window: Duration) -> bool {
    while q.front().is_some_and(|t| now.duration_since(*t) >= window) { q.pop_front(); }
    if q.len() >= max { return false; }
    q.push_back(now);
    true
}

/// Copia bytes nos dois sentidos ate um lado fechar.
fn splice(a: TcpStream, b: TcpStream) {
    let (Ok(a2), Ok(b2)) = (a.try_clone(), b.try_clone()) else { return };
    let pump = |mut from: TcpStream, mut to: TcpStream| {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Both);
        let _ = from.shutdown(std::net::Shutdown::Both);
    };
    let t = std::thread::spawn(move || pump(a, b2));
    pump(b, a2);
    let _ = t.join();
}

/// `duck relay [--listen ip:porta] [--secret S] [--fcm-credentials conta.json]`.
pub fn main(args: &[String]) -> i32 {
    let mut listen = "0.0.0.0:7879".to_string();
    let mut secret = std::env::var("DUCK_RELAY_SECRET").unwrap_or_default();
    let mut fcm_path = std::env::var("DUCK_RELAY_FCM_CREDENTIALS").unwrap_or_default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--listen" => if let Some(v) = it.next() { listen = v.clone() },
            "--secret" => if let Some(v) = it.next() { secret = v.clone() },
            "--fcm-credentials" => if let Some(v) = it.next() { fcm_path = v.clone() },
            _ => { eprintln!("uso: duck relay [--listen 0.0.0.0:7879] [--secret SENHA] [--fcm-credentials conta.json]  (ou DUCK_RELAY_SECRET, DUCK_RELAY_FCM_CREDENTIALS)"); return 2; }
        }
    }
    let fcm = if fcm_path.is_empty() { None } else {
        match crate::fcm::Fcm::load(&fcm_path) {
            Ok(f) => { println!("push do celular ligado (FCM, projeto {})", f.project()); Some(Arc::new(f)) }
            Err(e) => { eprintln!("duck relay: {e}"); return 1; }
        }
    };
    let l = match TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => { eprintln!("duck relay: {listen}: {e}"); return 1; }
    };
    println!("duck relay escutando em {listen}{}", if secret.is_empty() { " (sem senha)" } else { " (com senha)" });
    println!("Nos Ducks: painel Computadores > Relay, ou peer = {{ relay = 'ESTE_IP:{}' }} no ~/.duck-local.lua", crate::peer::port_of(&listen));
    serve_with(l, secret, fcm);
    0
}

/// Roda o relay num listener ja aberto (tambem usado pelos testes).
pub fn serve(l: TcpListener, secret: String) { serve_with(l, secret, None) }

pub fn serve_with(l: TcpListener, secret: String, fcm: Option<Arc<crate::fcm::Fcm>>) {
    let hub = Arc::new(Mutex::new(Hub::default()));
    // Batimento: derruba registros mortos e pedidos que ninguem aceitou.
    {
        let hub = hub.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            let mut h = hub.lock().unwrap();
            h.regs.retain(|_, s| s.write_all(b"{}\n").is_ok());
            h.waiting.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(20));
        });
    }
    for s in l.incoming().flatten() {
        let (hub, secret, fcm) = (hub.clone(), secret.clone(), fcm.clone());
        std::thread::spawn(move || relay_conn(hub, s, &secret, fcm));
    }
}

/// Linha `push`: confere o limite e manda pelo FCM (um pedido por token).
fn push_in(hub: &Mutex<Hub>, v: &Value, fcm: Option<&crate::fcm::Fcm>) -> Value {
    let Some(fcm) = fcm else { return json!({"ok": false, "error": "este relay nao tem push (falta --fcm-credentials)"}) };
    let tokens: Vec<&str> = v["push"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).filter(|t| !t.is_empty() && t.len() < 4096).take(16).collect();
    if tokens.is_empty() || !v["data"].is_object() { return json!({"ok": false, "error": "push sem token ou sem data"}); }
    let key = v["secret"].as_str().unwrap_or("").to_string();
    if !allow(hub.lock().unwrap().pushes.entry(key).or_default(), Instant::now(), PUSH_PER_MIN, Duration::from_secs(60)) {
        return json!({"ok": false, "error": "limite de 30 pushes por minuto"});
    }
    let (mut sent, mut errs) = (0, vec![]);
    for t in tokens {
        match fcm.send(t, &v["data"]) { Ok(()) => sent += 1, Err(e) => errs.push(json!({"token": crate::secure::short(t), "error": e})) }
    }
    json!({"ok": sent > 0 || errs.is_empty(), "sent": sent, "errors": errs, "error": if sent == 0 { errs.first().and_then(|e| e["error"].as_str()).unwrap_or("") } else { "" }})
}

fn relay_conn(hub: Arc<Mutex<Hub>>, mut s: TcpStream, secret: &str, fcm: Option<Arc<crate::fcm::Fcm>>) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    let ip = s.peer_addr().map(|a| a.ip()).unwrap_or(IpAddr::from([0, 0, 0, 0]));
    if hub.lock().unwrap().blocked(ip, Instant::now()) {
        let _ = send_line(&mut s, &json!({"ok": false, "code": "rate_limited", "error": "muitas tentativas erradas deste endereco: espere ate 15 minutos"}));
        return;
    }
    let Ok(line) = read_line(&mut s) else { return };
    let Ok(v) = serde_json::from_str::<Value>(&line) else { let _ = send_line(&mut s, &json!({"ok": false, "error": "json"})); return };
    let refuse = |s: &mut TcpStream, msg: &str| {
        hub.lock().unwrap().fail(ip, Instant::now());
        std::thread::sleep(Duration::from_millis(500));
        let _ = send_line(s, &json!({"ok": false, "error": msg}));
    };
    let secret_ok = secret.is_empty() || v["secret"].as_str().is_some_and(|x| ct_eq(x, secret));
    let hexkey = |x: &str| x.len() == 64 && x.chars().all(|c| c.is_ascii_hexdigit());
    // Discagem aceita o comeco da chave (convite traz 16 hexas), se for unico.
    let prefix = |x: &str| (16..=64).contains(&x.len()) && x.chars().all(|c| c.is_ascii_hexdigit());
    // Celular: so a discagem, com o token dele no lugar do segredo.
    if !secret_ok && !(v["dial"].is_string() && v["token"].is_string()) { return refuse(&mut s, "senha do relay errada"); }
    if let Some(k) = v["register"].as_str().filter(|k| hexkey(k)) {
        if send_line(&mut s, &json!({"ok": true})).is_err() { return; }
        let _ = s.set_read_timeout(None);
        let k = k.to_lowercase();
        {
            let mut h = hub.lock().unwrap();
            if let Ok(c) = s.try_clone() { h.regs.insert(k.clone(), c); }
            h.tokens.insert(k.clone(), parse_tokens(&v["tokens"]));
        }
        // Fica ate o Duck fechar (o batimento descobre se morreu), lendo as
        // atualizacoes da lista de tokens.
        while let Ok(line) = read_line(&mut s) {
            if let Ok(u) = serde_json::from_str::<Value>(&line) {
                if u.get("tokens").is_some() { hub.lock().unwrap().tokens.insert(k.clone(), parse_tokens(&u["tokens"])); }
            }
        }
        let mut h = hub.lock().unwrap();
        if h.regs.get(&k).and_then(|r| r.peer_addr().ok()) == s.peer_addr().ok() { h.regs.remove(&k); h.tokens.remove(&k); }
    } else if let Some(want) = v["dial"].as_str().filter(|k| prefix(k)) {
        let id = crate::secure::random_hex(8);
        {
            let mut h = hub.lock().unwrap();
            let want = want.to_lowercase();
            let found: Vec<String> = h.regs.keys().filter(|k| k.starts_with(&want)).cloned().collect();
            if found.len() > 1 { drop(h); let _ = send_line(&mut s, &json!({"ok": false, "error": "chave ambigua no relay"})); return; }
            let k = found.into_iter().next().unwrap_or(want);
            // Duck desligado: nao e erro do celular (nao conta para o bloqueio).
            if !h.regs.contains_key(&k) {
                drop(h);
                let _ = send_line(&mut s, &json!({"ok": false, "error": "o outro Duck nao esta conectado a este relay"}));
                return;
            }
            if !secret_ok {
                let t = token_hash(v["token"].as_str().unwrap_or(""));
                let known = h.tokens.get(&k).is_some_and(|set| set.iter().any(|x| ct_eq(x, &t)));
                if !known { drop(h); return refuse(&mut s, "token do celular invalido neste relay: pareie de novo"); }
            }
            let ok = h.regs.get_mut(&k).is_some_and(|c| send_line(c, &json!({"incoming": id})).is_ok());
            if !ok {
                h.regs.remove(&k);
                drop(h);
                let _ = send_line(&mut s, &json!({"ok": false, "error": "o outro Duck nao esta conectado a este relay"}));
                return;
            }
            let Ok(c) = s.try_clone() else { return };
            h.waiting.insert(id, (c, Instant::now()));
        }
        // A conexao fica com o hub; o accept responde e emenda.
    } else if v.get("push").is_some() {
        let r = push_in(&hub, &v, fcm.as_deref());
        let _ = send_line(&mut s, &r);
    } else if let Some(id) = v["accept"].as_str() {
        let Some((mut d, _)) = hub.lock().unwrap().waiting.remove(id) else {
            let _ = send_line(&mut s, &json!({"ok": false, "error": "pedido expirou"}));
            return;
        };
        if send_line(&mut d, &json!({"ok": true})).is_err() || send_line(&mut s, &json!({"ok": true})).is_err() { return; }
        let _ = s.set_read_timeout(None);
        let _ = d.set_read_timeout(None);
        splice(d, s);
    } else {
        let _ = send_line(&mut s, &json!({"ok": false, "error": "pedido desconhecido"}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limite_de_push() {
        let mut q = VecDeque::new();
        let t0 = Instant::now();
        for i in 0..30 { assert!(allow(&mut q, t0 + Duration::from_millis(i), 30, Duration::from_secs(60))); }
        assert!(!allow(&mut q, t0 + Duration::from_secs(30), 30, Duration::from_secs(60)));
        assert!(allow(&mut q, t0 + Duration::from_secs(61), 30, Duration::from_secs(60)));
        // Sem FCM o relay recusa o push (sem travar).
        let hub = Mutex::new(Hub::default());
        let r = push_in(&hub, &json!({"push": ["t"], "secret": "s", "data": {"kind": "done"}}), None);
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("fcm-credentials"));
    }

    /// Registro, discagem e bytes indo e voltando pelo relay.
    #[test]
    fn relay_emenda() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        std::thread::spawn(move || serve(l, "s3nha".into()));
        let key = "ab".repeat(32);
        let got = Arc::new(Mutex::new(String::new()));
        let g = got.clone();
        let handle: Arc<dyn Fn(TcpStream) + Send + Sync> = Arc::new(move |mut c: TcpStream| {
            let mut b = [0u8; 5];
            c.read_exact(&mut b).unwrap();
            *g.lock().unwrap() = String::from_utf8_lossy(&b).to_string();
            c.write_all(b"pong!").unwrap();
        });
        let status = Arc::new(Mutex::new(String::new()));
        {
            let (a, k, st) = (addr.clone(), key.clone(), status.clone());
            std::thread::spawn(move || client_loop(a, "s3nha".into(), k, st, handle, Arc::new(|| vec![token_hash("tok-celular")])));
        }
        // Espera registrar.
        for _ in 0..50 { if status.lock().unwrap().starts_with("conectado") { break; } std::thread::sleep(Duration::from_millis(20)); }
        assert!(dial(&addr, "errada", &key).unwrap_err().contains("senha"));
        assert!(dial(&addr, "s3nha", &"cd".repeat(32)).unwrap_err().contains("nao esta conectado"));
        // Pelo comeco da chave (convite).
        let mut p = dial(&addr, "s3nha", &key[..16]).unwrap();
        p.write_all(b"oi!!!").unwrap();
        let mut b0 = [0u8; 5];
        p.read_exact(&mut b0).unwrap();
        assert_eq!(&b0, b"pong!");
        let mut s = dial(&addr, "s3nha", &key).unwrap();
        s.write_all(b"ping!").unwrap();
        let mut b = [0u8; 5];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"pong!");
        assert_eq!(*got.lock().unwrap(), "ping!");
        // Celular: disca com o token dele, sem o segredo do relay.
        let mut t = dial_token(&addr, "tok-celular", &key).unwrap();
        t.write_all(b"cel!!").unwrap();
        let mut b2 = [0u8; 5];
        t.read_exact(&mut b2).unwrap();
        assert_eq!(&b2, b"pong!");
        assert!(dial_token(&addr, "outro-token", &key).unwrap_err().contains("token"));
        // Duck desligado: avisa que nao esta conectado, sem contar erro do IP.
        for _ in 0..FAILS_MAX + 2 {
            assert!(dial_token(&addr, "tok-celular", &"cd".repeat(32)).unwrap_err().contains("nao esta conectado"));
        }
        assert!(dial_token(&addr, "tok-celular", &key).is_ok(), "nao bloqueou o IP");
        // Token valido nao serve para registrar nem para push (so discar).
        let mut s2 = connect(&addr).unwrap();
        send_line(&mut s2, &json!({"register": "ef".repeat(32), "token": "tok-celular"})).unwrap();
        assert!(read_line(&mut s2).unwrap().contains("senha"));
    }

    #[test]
    fn bloqueia_ip_que_erra_muito() {
        let mut h = Hub::default();
        let ip = IpAddr::from([10, 0, 0, 1]);
        let t0 = Instant::now();
        for i in 0..FAILS_MAX - 1 { h.fail(ip, t0 + Duration::from_secs(i as u64)); }
        assert!(!h.blocked(ip, t0 + Duration::from_secs(60)));
        h.fail(ip, t0 + Duration::from_secs(61));
        assert!(h.blocked(ip, t0 + Duration::from_secs(62)));
        assert!(!h.blocked(IpAddr::from([10, 0, 0, 2]), t0 + Duration::from_secs(62)), "outro IP nao");
        assert!(!h.blocked(ip, t0 + FAILS_WINDOW + Duration::from_secs(62)), "passa sozinho");
    }

    #[test]
    fn lista_de_tokens_so_aceita_hash() {
        let ok = token_hash("x");
        let set = parse_tokens(&json!([ok, "curto", 12, "zz".repeat(32)]));
        assert_eq!(set.len(), 1);
        assert!(set.contains(&ok));
    }
}
