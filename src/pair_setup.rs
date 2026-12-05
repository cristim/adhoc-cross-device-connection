//! Companion-Link PairSetup (M1..M6) client over SRP-6a (RFC 5054 3072-bit, SHA-512)
//! and Ed25519 long-term key exchange.

use anyhow::{bail, ensure, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use openssl::bn::{BigNum, BigNumContext};
use rand::RngCore;
use sha2::{Digest, Sha512};
use std::path::Path;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::companion::{hkdf_sha512, PacketType};
use crate::opack::{self, Value};
use crate::tlv8::Tlv8;

const N_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1",
    "29024E088A67CC74020BBEA63B139B22514A08798E3404DD",
    "EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245",
    "E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3D",
    "C2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F",
    "83655D23DCA3AD961C62F356208552BB9ED529077096966D",
    "670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9",
    "DE2BCBF6955817183995497CEA956AE515D2261898FA0510",
    "15728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64",
    "ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7",
    "ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6B",
    "F12FFA06D98A0864D87602733EC86A64521F2B18177B200C",
    "BBE117577A615D6C770988C0BAD946E208E24FA074E5AB31",
    "43DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
);
const N_BYTES: usize = 384;

const PAIR_SETUP_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const PTYPE_PAIR_SETUP_START: u8 = 0x03;
const PTYPE_PAIR_SETUP_NEXT: u8 = 0x04;

mod tlv {
    pub const METHOD: u8 = 0x00;
    pub const IDENTIFIER: u8 = 0x01;
    pub const SALT: u8 = 0x02;
    pub const PUBLIC_KEY: u8 = 0x03;
    pub const PROOF: u8 = 0x04;
    pub const ENCRYPTED_DATA: u8 = 0x05;
    pub const STATE: u8 = 0x06;
    pub const ERROR: u8 = 0x07;
    pub const RETRY_DELAY: u8 = 0x08;
    pub const SIGNATURE: u8 = 0x0A;
}

fn ps_nonce(label: &[u8; 8]) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(label);
    *Nonce::from_slice(&n)
}

fn sha512(data: &[u8]) -> [u8; 64] {
    Sha512::digest(data).into()
}

fn pad384(bn: &BigNum) -> Result<[u8; N_BYTES]> {
    let raw = bn.to_vec();
    ensure!(raw.len() <= N_BYTES, "BigNum exceeds 384 bytes");
    let mut out = [0u8; N_BYTES];
    out[N_BYTES - raw.len()..].copy_from_slice(&raw);
    Ok(out)
}

fn wrap_pd(tlv: &Tlv8, pw_ty: Option<u64>, au_ty: Option<u64>) -> Vec<u8> {
    let mut pairs = Vec::new();
    if let Some(ty) = pw_ty {
        pairs.push((Value::Str("_pwTy".into()), Value::Int(ty)));
    }
    if let Some(au) = au_ty {
        pairs.push((Value::Str("_auTy".into()), Value::Int(au)));
    }
    pairs.push((Value::Str("_pd".into()), Value::Bytes(tlv.encode())));
    opack::encode(&Value::Dict(pairs))
}

async fn write_raw_packet<S: AsyncWrite + Unpin>(
    stream: &mut S,
    ptype: u8,
    body: &[u8],
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    ensure!(body.len() <= 0xff_ffff, "packet body too large");
    let n = body.len() as u32;
    let hdr = [ptype, (n >> 16) as u8, (n >> 8) as u8, n as u8];
    stream.write_all(&hdr).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_pd_tlv<S: AsyncRead + Unpin>(stream: &mut S, expected_state: u8) -> Result<Tlv8> {
    tokio::time::timeout(
        PAIR_SETUP_READ_TIMEOUT,
        read_pd_tlv_untimed(stream, expected_state),
    )
    .await
    .map_err(|_| anyhow::anyhow!("PairSetup read timed out after {PAIR_SETUP_READ_TIMEOUT:?}"))?
}

async fn read_pd_tlv_untimed<S: AsyncRead + Unpin>(
    stream: &mut S,
    expected_state: u8,
) -> Result<Tlv8> {
    // Use ContinuityPacket framing reader by reading header + body directly.
    use tokio::io::AsyncReadExt;
    let mut hdr = [0u8; 4];
    stream
        .read_exact(&mut hdr)
        .await
        .context("reading PairSetup response header")?;
    ensure!(
        hdr[0] == PTYPE_PAIR_SETUP_NEXT || hdr[0] == PacketType::PairVerifyContinue as u8,
        "unexpected PairSetup packet type {:#04x}",
        hdr[0]
    );
    let len = ((hdr[1] as usize) << 16) | ((hdr[2] as usize) << 8) | hdr[3] as usize;
    ensure!(len <= 64 * 1024, "PairSetup response too large ({len})");
    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .await
        .context("reading PairSetup response body")?;
    let dict = opack::decode(&body).context("decoding PairSetup OPACK")?;
    let pd = dict
        .get("_pd")
        .and_then(Value::as_bytes)
        .context("PairSetup response missing _pd")?;
    let t = Tlv8::decode(pd);
    if let Some(err) = t.get(tlv::ERROR) {
        let delay = t.get(tlv::RETRY_DELAY).map(hex::encode);
        bail!(
            "PairSetup server returned error {} (state={expected_state}, retry_delay={delay:?})",
            hex::encode(err)
        );
    }
    ensure!(
        t.get(tlv::STATE) == Some(&[expected_state]),
        "PairSetup state mismatch (expected {expected_state}, got {:?})",
        t.get(tlv::STATE)
    );
    Ok(t)
}

pub struct PairedPeer {
    pub pairing_id: String,
    pub label: String,
    pub peer_edpk: VerifyingKey,
    pub our_sk: SigningKey,
}

/// Drive Transient PairSetup M1..M4 (`Flags=0x10`, `fixedPIN="public"`) over `stream`
/// and return the derived 64-byte SRP-6a session key (`K = SHA-512(pad384(S))`).
///
/// On `macOS 26.1`, `rapportd` transitions directly from Transient M4 into the
/// encrypted `ContentChannel` derived from this session key with `salt = b""` and
/// `info = b"ClientEncrypt-main"` / `b"ServerEncrypt-main"`.
pub async fn run_transient_pair_setup<S>(mut stream: &mut S, pin: &str) -> Result<[u8; 64]>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut m1 = Tlv8::new();
    m1.push_u8(tlv::METHOD, 0)
        .push_u8(tlv::STATE, 1)
        .push_u8(0x13, 0x10);
    write_raw_packet(
        &mut stream,
        PTYPE_PAIR_SETUP_START,
        &wrap_pd(&m1, None, None),
    )
    .await
    .context("sending Transient PairSetup M1")?;

    let m2 = read_pd_tlv(&mut stream, 2)
        .await
        .context("reading Transient PairSetup M2")?;
    let salt = m2.get(tlv::SALT).context("M2 missing salt")?;
    let b_bytes = m2.get(tlv::PUBLIC_KEY).context("M2 missing public key B")?;
    ensure!(
        b_bytes.len() == N_BYTES,
        "M2 B length {} != 384",
        b_bytes.len()
    );

    let mut a_rand = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut a_rand);
    let srp = compute_srp_client(salt, b_bytes, &a_rand, pin)?;

    let mut m3 = Tlv8::new();
    m3.push_u8(tlv::STATE, 3)
        .push(tlv::PUBLIC_KEY, srp.a_bytes.to_vec())
        .push(tlv::PROOF, srp.m1_proof.to_vec());
    write_raw_packet(
        &mut stream,
        PTYPE_PAIR_SETUP_NEXT,
        &wrap_pd(&m3, None, None),
    )
    .await
    .context("sending Transient PairSetup M3")?;

    let m4 = read_pd_tlv(&mut stream, 4)
        .await
        .context("reading Transient PairSetup M4")?;
    let m2_proof = m4.get(tlv::PROOF).context("M4 missing server proof")?;
    ensure!(
        m2_proof == srp.exp_m2,
        "Transient PairSetup M4 server proof mismatch"
    );

    Ok(srp.session_key)
}

struct SrpClientOutput {
    a_bytes: [u8; N_BYTES],
    session_key: [u8; 64],
    m1_proof: [u8; 64],
    exp_m2: [u8; 64],
}

fn compute_srp_client(
    salt: &[u8],
    b_bytes: &[u8],
    a_rand: &[u8],
    pin: &str,
) -> Result<SrpClientOutput> {
    let n = BigNum::from_hex_str(N_HEX)?;
    let g = BigNum::from_u32(5)?;
    let mut ctx = BigNumContext::new()?;

    let a = BigNum::from_slice(a_rand)?;
    let mut a_pub = BigNum::new()?;
    a_pub.mod_exp(&g, &a, &n, &mut ctx)?;
    let a_bytes = pad384(&a_pub)?;

    let b_bn = BigNum::from_slice(b_bytes)?;
    let zero_rem = BigNum::new()?;
    let mut b_mod_n = BigNum::new()?;
    b_mod_n.nnmod(&b_bn, &n, &mut ctx)?;
    ensure!(b_mod_n != zero_rem, "invalid SRP-6a server public key B");

    let n_pad = pad384(&n)?;
    let g_pad = pad384(&g)?;
    let mut k_in = Vec::with_capacity(N_BYTES * 2);
    k_in.extend_from_slice(&n_pad);
    k_in.extend_from_slice(&g_pad);
    let k = BigNum::from_slice(&sha512(&k_in))?;

    let mut u_in = Vec::with_capacity(N_BYTES * 2);
    u_in.extend_from_slice(&a_bytes);
    u_in.extend_from_slice(b_bytes);
    let u = BigNum::from_slice(&sha512(&u_in))?;
    ensure!(u != zero_rem, "invalid SRP-6a u=0");

    let up_hash = sha512(format!("Pair-Setup:{pin}").as_bytes());
    let mut x_in = Vec::with_capacity(salt.len() + 64);
    x_in.extend_from_slice(salt);
    x_in.extend_from_slice(&up_hash);
    let x = BigNum::from_slice(&sha512(&x_in))?;

    let mut gx = BigNum::new()?;
    gx.mod_exp(&g, &x, &n, &mut ctx)?;
    let mut kgx = BigNum::new()?;
    kgx.mod_mul(&k, &gx, &n, &mut ctx)?;
    let mut base = BigNum::new()?;
    base.mod_sub(&b_bn, &kgx, &n, &mut ctx)?;
    let mut ux = BigNum::new()?;
    ux.checked_mul(&u, &x, &mut ctx)?;
    let mut exp = BigNum::new()?;
    exp.checked_add(&a, &ux)?;
    let mut s_bn = BigNum::new()?;
    s_bn.mod_exp(&base, &exp, &n, &mut ctx)?;
    let s_bytes = pad384(&s_bn)?;
    let session_key = sha512(&s_bytes);

    // CoreCrypto `ccsrp` hashes the minimal 1-byte generator `[0x05]` for H(g) in
    // H(N) XOR H(g), while `k = H(pad384(N) || pad384(g))` uses 384-byte padded `g`.
    let hn = sha512(&n_pad);
    let hg = sha512(&[5u8]);
    let mut h_xor = [0u8; 64];
    for i in 0..64 {
        h_xor[i] = hn[i] ^ hg[i];
    }
    let h_user = sha512(b"Pair-Setup");
    let mut m1_ctx = Sha512::new();
    m1_ctx.update(h_xor);
    m1_ctx.update(h_user);
    m1_ctx.update(salt);
    m1_ctx.update(a_bytes);
    m1_ctx.update(b_bytes);
    m1_ctx.update(session_key);
    let m1_proof: [u8; 64] = m1_ctx.finalize().into();

    let mut exp_m2_ctx = Sha512::new();
    exp_m2_ctx.update(a_bytes);
    exp_m2_ctx.update(m1_proof);
    exp_m2_ctx.update(session_key);
    let exp_m2: [u8; 64] = exp_m2_ctx.finalize().into();

    Ok(SrpClientOutput {
        a_bytes,
        session_key,
        m1_proof,
        exp_m2,
    })
}

/// Drive PairSetup M1..M6 over `stream`. `pin_fn` is called after M2 is received
/// (so the server's BuiltInUI PIN prompt stays visible on screen while the TCP
/// connection remains open).
pub async fn run_pair_setup<S, F, Fut>(
    mut stream: S,
    client_pairing_id: Option<&str>,
    pin_fn: F,
) -> Result<PairedPeer>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    if let Some(id) = client_pairing_id {
        ensure!(!id.trim().is_empty(), "--pairing-id must not be blank");
    }
    // M1: Method=0 (PairSetup), State=1, _pwTy=0 (Unspecified -> fixedPIN="public"),
    // _auTy=8 (SessionPaired -> server.flags=0x80 non-transient M1..M6).
    let mut m1 = Tlv8::new();
    m1.push_u8(tlv::METHOD, 0).push_u8(tlv::STATE, 1);
    write_raw_packet(
        &mut stream,
        PTYPE_PAIR_SETUP_START,
        &wrap_pd(&m1, Some(0), Some(8)),
    )
    .await
    .context("sending PairSetup M1")?;

    // M2: Salt + B.
    let m2 = read_pd_tlv(&mut stream, 2)
        .await
        .context("reading PairSetup M2")?;
    let salt = m2.get(tlv::SALT).context("M2 missing salt")?;
    let b_bytes = m2.get(tlv::PUBLIC_KEY).context("M2 missing public key B")?;
    ensure!(
        b_bytes.len() == N_BYTES,
        "M2 B length {} != 384",
        b_bytes.len()
    );

    // Keep TCP connection open while waiting for the PIN (defaults to "public").
    let pin = pin_fn().await?;
    let pin = pin.trim();
    ensure!(!pin.is_empty(), "empty PIN");

    let mut a_rand = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut a_rand);
    let srp = compute_srp_client(salt, b_bytes, &a_rand, pin)?;

    // M3: State=3, PublicKey=A, Proof=M1.
    let mut m3 = Tlv8::new();
    m3.push_u8(tlv::STATE, 3)
        .push(tlv::PUBLIC_KEY, srp.a_bytes.to_vec())
        .push(tlv::PROOF, srp.m1_proof.to_vec());
    write_raw_packet(
        &mut stream,
        PTYPE_PAIR_SETUP_NEXT,
        &wrap_pd(&m3, None, None),
    )
    .await
    .context("sending PairSetup M3")?;

    // M4: verify server proof M2.
    let m4 = read_pd_tlv(&mut stream, 4)
        .await
        .context("reading PairSetup M4")?;
