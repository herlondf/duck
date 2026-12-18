//! Assinatura dos releases: o formato do `ssh-keygen -Y sign` (SSHSIG) com
//! chave Ed25519. O workflow de release assina o SHA256SUMS; o atualizador
//! confere com a chave publica embutida antes de confiar em qualquer pacote.
//! O mesmo arquivo `.sig` se confere fora do Duck com
//! `ssh-keygen -Y verify` (o get.sh e o get.ps1 fazem isso).
//!
//! Formato (PROTOCOL.sshsig do OpenSSH): o blob armado em base64 tem
//! "SSHSIG", versao, chave publica, namespace, reservado, algoritmo de hash e
//! a assinatura. O que se assina e "SSHSIG" + namespace + reservado + hash +
//! H(mensagem), cada campo como string ssh (u32 big-endian + bytes).

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};

/// Chave publica dos releases (a privada fica no secret DUCK_SIGNING_KEY do
/// repositorio). Trocar a chave: publicar um release assinado pela antiga
/// que ja traga a nova aqui.
pub const RELEASE_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINL22VdjoTwIg519rlJ8hvTnQl0Ur1CcQazM07RtLriq duck-release";

/// Namespace das assinaturas de release (`ssh-keygen -n`).
pub const NAMESPACE: &str = "duck-release";

/// Confere `sig` (o .sig armado) sobre `msg` com a chave `pubkey`
/// ("ssh-ed25519 <base64> [comentario]") e o namespace `ns`.
pub fn verify(pubkey: &str, ns: &str, msg: &[u8], sig: &str) -> Result<(), String> {
    let want = parse_pubkey(pubkey)?;
    let body: String = sig.lines().map(str::trim)
        .skip_while(|l| *l != "-----BEGIN SSH SIGNATURE-----").skip(1)
        .take_while(|l| *l != "-----END SSH SIGNATURE-----").collect();
    let blob = base64::engine::general_purpose::STANDARD.decode(body.as_bytes()).map_err(|_| "assinatura ilegivel")?;
    let mut r = Reader(&blob);
    if r.take(6)? != b"SSHSIG" { return Err("nao e uma assinatura ssh".into()); }
    if r.u32()? != 1 { return Err("versao de assinatura desconhecida".into()); }
    let key = ed25519_from_wire(r.string()?, "ssh-ed25519")?;
    let sig_ns = r.string()?;
    let reserved = r.string()?;
    let hash = r.string()?;
    let sig_wire = r.string()?;
    if key != want { return Err("assinado por outra chave".into()); }
    if sig_ns != ns.as_bytes() { return Err("assinatura de outro uso (namespace)".into()); }
    let digest: Vec<u8> = match hash {
        b"sha512" => Sha512::digest(msg).to_vec(),
        b"sha256" => Sha256::digest(msg).to_vec(),
        _ => return Err("hash da assinatura desconhecido".into()),
    };
    let raw: [u8; 64] = ed25519_from_wire(sig_wire, "ssh-ed25519")?.try_into().map_err(|_| "assinatura com tamanho errado")?;
    let mut signed = b"SSHSIG".to_vec();
    for f in [ns.as_bytes(), reserved, hash, &digest] { put_string(&mut signed, f); }
    let vk = VerifyingKey::from_bytes(&want.try_into().map_err(|_| "chave com tamanho errado")?).map_err(|_| "chave invalida")?;
    vk.verify_strict(&signed, &Signature::from_bytes(&raw)).map_err(|_| "assinatura nao confere".to_string())
}

/// Os 32 bytes da chave de "ssh-ed25519 AAAA... comentario".
fn parse_pubkey(line: &str) -> Result<Vec<u8>, String> {
    let mut it = line.split_whitespace();
    if it.next() != Some("ssh-ed25519") { return Err("chave publica nao e ed25519".into()); }
    let wire = base64::engine::general_purpose::STANDARD.decode(it.next().unwrap_or("")).map_err(|_| "chave publica ilegivel")?;
    ed25519_from_wire(&wire, "ssh-ed25519").map(|k| k.to_vec())
}

/// string(tipo) + string(dados), devolve os dados.
fn ed25519_from_wire<'a>(wire: &'a [u8], kind: &str) -> Result<&'a [u8], String> {
    let mut r = Reader(wire);
    if r.string()? != kind.as_bytes() { return Err(format!("esperava {kind}")); }
    let data = r.string()?;
    if !r.0.is_empty() { return Err("sobra no fim".into()); }
    Ok(data)
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend((s.len() as u32).to_be_bytes());
    out.extend(s);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n { return Err("assinatura truncada".into()); }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<&'a [u8], String> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Chave e assinaturas de TESTE (ssh-keygen -Y sign), nao a dos releases.
    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEe582rBMAEd4/Asnyx7ko5i53NcRTqtKTCfiKmjyahF test";
    const MSG: &[u8] = b"abc123  duck-linux-x86_64.tar.gz\n";
    const OK: &str = "-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgR7nzasEwAR3j8CyfLHuSjmLnc1
xFOq0pMJ+IqaPJqEUAAAAMZHVjay1yZWxlYXNlAAAAAAAAAAZzaGE1MTIAAABTAAAAC3Nz
aC1lZDI1NTE5AAAAQCvJvbZNgYkhfjDjqY6PuzOwXaIjjdsEUE35VH8HqA0hb0L31RRhEr
FffiU6N2GvVJJpjbROCqM73GegcsrtkAs=
-----END SSH SIGNATURE-----
";
    const OTHER_NS: &str = "-----BEGIN SSH SIGNATURE-----
U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgR7nzasEwAR3j8CyfLHuSjmLnc1
xFOq0pMJ+IqaPJqEUAAAAIb3V0cm8tbnMAAAAAAAAABnNoYTUxMgAAAFMAAAALc3NoLWVk
MjU1MTkAAABA4Z8gcD20rcEQHYu1szOBc5pPfLOC9v1aTl8E6JlydYgUJ7wmYJ2Z0nTezu
PsrmnwTcbaPw5M7zLGRb7EDw6AAw==
-----END SSH SIGNATURE-----
";

    #[test]
    fn assinatura_boa() { assert_eq!(verify(KEY, NAMESPACE, MSG, OK), Ok(())); }

    #[test]
    fn mensagem_alterada() { assert!(verify(KEY, NAMESPACE, b"abc124  duck-linux-x86_64.tar.gz\n", OK).is_err()); }

    #[test]
    fn outra_chave() { assert_eq!(verify(RELEASE_KEY, NAMESPACE, MSG, OK), Err("assinado por outra chave".into())); }

    #[test]
    fn outro_namespace() { assert!(verify(KEY, NAMESPACE, MSG, OTHER_NS).is_err()); }

    #[test]
    fn lixo() {
        assert!(verify(KEY, NAMESPACE, MSG, "").is_err());
        assert!(verify(KEY, NAMESPACE, MSG, "-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----").is_err());
    }

    #[test]
    fn chave_do_release_e_valida() { assert!(parse_pubkey(RELEASE_KEY).is_ok_and(|k| k.len() == 32)); }
}
