//! Who signed an APK. The certificates are read, not verified: the file was
//! chosen by the owner of the device, and checking a digest over all of it
//! would read hundreds of megabytes.
use crate::zip::Zip;
use std::sync::atomic::{AtomicUsize, Ordering};

pub type BloodSigBlockFn = unsafe extern "C" fn(*const u8, usize, *mut u32, *mut u8, usize, *mut usize) -> i32;
pub type BloodPkcs7Fn = unsafe extern "C" fn(*const u8, usize, *mut u8, usize, *mut usize) -> i32;

static BLOOD_SIG_BLOCK: AtomicUsize = AtomicUsize::new(0);
static BLOOD_PKCS7: AtomicUsize = AtomicUsize::new(0);

/// Register pure-Blood implementations for APK Sig Block v2/v3 and PKCS#7 parsing.
pub fn register_blood(sig_block: BloodSigBlockFn, pkcs7: BloodPkcs7Fn) {
    BLOOD_SIG_BLOCK.store(sig_block as usize, Ordering::Release);
    BLOOD_PKCS7.store(pkcs7 as usize, Ordering::Release);
}

pub fn blood_active() -> bool {
    BLOOD_SIG_BLOCK.load(Ordering::Acquire) != 0 && BLOOD_PKCS7.load(Ordering::Acquire) != 0
}

fn call_blood_sig_block(b: &[u8]) -> Option<(u32, Vec<Vec<u8>>)> {
    let fp = BLOOD_SIG_BLOCK.load(Ordering::Acquire);
    if fp == 0 {
        return None;
    }
    let f: BloodSigBlockFn = unsafe { std::mem::transmute(fp) };
    let mut cap = 64 << 10;
    loop {
        let mut buf = vec![0u8; cap];
        let mut scheme: u32 = 0;
        let mut out_len: usize = 0;
        let rc = unsafe { f(b.as_ptr(), b.len(), &mut scheme, buf.as_mut_ptr(), buf.len(), &mut out_len) };
        if rc == -2 && out_len > cap && out_len <= (4 << 20) {
            cap = out_len;
            continue;
        }
        if rc != 0 || out_len == 0 || out_len > buf.len() {
            return None;
        }
        let mut certs = vec![];
        let mut pos = 0usize;
        while pos + 4 <= out_len {
            let n = u32::from_le_bytes(buf[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;
            if pos + n > out_len {
                return None;
            }
            certs.push(buf[pos..pos + n].to_vec());
            pos += n;
        }
        return (!certs.is_empty()).then_some((scheme, certs));
    }
}

fn call_blood_pkcs7(d: &[u8]) -> Option<Vec<u8>> {
    let fp = BLOOD_PKCS7.load(Ordering::Acquire);
    if fp == 0 {
        return None;
    }
    let f: BloodPkcs7Fn = unsafe { std::mem::transmute(fp) };
    let mut cap = 64 << 10;
    loop {
        let mut buf = vec![0u8; cap];
        let mut out_len: usize = 0;
        let rc = unsafe { f(d.as_ptr(), d.len(), buf.as_mut_ptr(), buf.len(), &mut out_len) };
        if rc == -2 && out_len > cap && out_len <= (4 << 20) {
            cap = out_len;
            continue;
        }
        if rc != 0 || out_len == 0 || out_len > buf.len() {
            return None;
        }
        buf.truncate(out_len);
        return Some(buf);
    }
}
/// First `n` bytes behind a length prefix of 32 bits, and what follows.
fn part(b: &[u8]) -> Option<(&[u8], &[u8])> { let n = u32::from_le_bytes(b.get(..4)?.try_into().ok()?) as usize; Some((b.get(4..4 + n)?, &b[4 + n..])) }
fn at(d: &'static [u8], o: usize, n: usize) -> &'static [u8] { crate::mem::at(d, o, n); &d[o..o + n] }
/// One DER element: tag, content, whole element, rest.
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8], &[u8])> {
    let (t, l) = (*b.first()?, *b.get(1)? as usize);
    let (h, n) = if l < 128 { (2, l) } else { let k = l & 127; if k > 4 { return None; } (2 + k, b.get(2..2 + k)?.iter().fold(0usize, |a, x| a << 8 | *x as usize)) };
    Some((t, b.get(h..h + n)?, &b[..h + n], &b[h + n..]))
}
/// (scheme, certificates in DER)
pub fn read(z: &Zip) -> Option<(u32, Vec<Vec<u8>>)> {
    let cd = z.cd;
    if cd > 32 {
        let foot = at(z.data, cd - 24, 24);
        if foot.ends_with(b"APK Sig Block 42") {
            let n = u64::from_le_bytes(foot[..8].try_into().unwrap()) as usize;
            if (24..=cd).contains(&n) {
                let b = at(z.data, cd - n, n - 24);
                if BLOOD_SIG_BLOCK.load(Ordering::Acquire) != 0 {
                    if let Some(res) = call_blood_sig_block(b) {
                        return Some(res);
                    }
                } else {
                    let mut b = b;
                    let mut found: Vec<(u32, &[u8])> = vec![];
                    while b.len() > 12 { let l = u64::from_le_bytes(b[..8].try_into().unwrap()) as usize; if l < 4 || l > b.len() - 8 { break; } found.push((u32::from_le_bytes(b[8..12].try_into().unwrap()), &b[12..8 + l])); b = &b[8 + l..]; }
                    for (id, scheme) in [(0xf053_68c0, 3), (0x7109_871a, 2)] {
                        if let Some(v) = found.iter().find(|f| f.0 == id).and_then(|f| signers(f.1)) { if !v.is_empty() { return Some((scheme, v)); } }
                    }
                }
            }
        }
    }
    for i in 0..z.count {
        let e = crate::zip::Entry::at(z.nth(i));
        if e.name.starts_with(b"META-INF/") && [&b".RSA"[..], b".DSA", b".EC"].iter().any(|x| e.name.ends_with(x)) {
            let d = z.read(std::str::from_utf8(e.name).ok()?)?;
            let cert = if BLOOD_PKCS7.load(Ordering::Acquire) != 0 {
                call_blood_pkcs7(&d)
            } else {
                pkcs7(&d)
            };
            return cert.map(|c| (1, vec![c]));
        }
    }
    None
}
fn signers(v: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut l = part(v)?.0;
    let mut o = vec![];
    while !l.is_empty() {
        let (s, r) = part(l)?;
        let signed = part(s)?.0;
        let (_digests, x) = part(signed)?;
        o.push(part(part(x)?.0)?.0.to_vec()); // the first one is the signer's own
        l = r;
    }
    Some(o)
}
/// The first certificate of a PKCS #7 SignedData.
fn pkcs7(d: &[u8]) -> Option<Vec<u8>> {
    let c = der(d)?.1;
    let r = der(c)?.3; // behind the object identifier
    let mut s = der(der(r)?.1)?.1;
    while !s.is_empty() { let (t, v, _, n) = der(s)?; if t == 0xa0 { return der(v).map(|c| c.2.to_vec()); } s = n; }
    None
}
