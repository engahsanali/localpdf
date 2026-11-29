//! Empty-password validation for the PDF Standard security handler.

use std::time::Instant;

use windows::Win32::Security::Cryptography::{
    BCryptDestroyKey, BCryptEncrypt, BCryptGenerateSymmetricKey, BCryptHash,
    BCRYPT_AES_CBC_ALG_HANDLE, BCRYPT_ALG_HANDLE, BCRYPT_FLAGS, BCRYPT_MD5_ALG_HANDLE,
    BCRYPT_RC4_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCRYPT_SHA384_ALG_HANDLE,
    BCRYPT_SHA512_ALG_HANDLE,
};

use super::{number, pdf_string, Dict, Tokens};

const PADDING: [u8; 32] = [
    0x28, 0xbf, 0x4e, 0x5e, 0x4e, 0x75, 0x8a, 0x41, 0x64, 0x00, 0x4e, 0x56, 0xff, 0xfa, 0x01, 0x08,
    0x2e, 0x2e, 0x00, 0xb6, 0xd0, 0x68, 0x3e, 0x80, 0x2f, 0x0c, 0xa9, 0xfe, 0x64, 0x53, 0x69, 0x7a,
];

pub(super) fn required(dict: &Dict<'_>, trailer: &Dict<'_>, deadline: Instant) -> Option<bool> {
    if *dict.get(b"/Filter".as_slice())? != b"/Standard" || Instant::now() >= deadline {
        return None;
    }
    let revision: u8 = number(dict.get(b"/R".as_slice())?)?;
    let version: u8 = number(dict.get(b"/V".as_slice())?)?;
    let permissions: i32 = number(dict.get(b"/P".as_slice())?)?;
    let user = pdf_string(dict.get(b"/U".as_slice())?)?;
    let owner = pdf_string(dict.get(b"/O".as_slice())?)?;
    if !matches!(
        dict.get(b"/EncryptMetadata".as_slice()).copied(),
        None | Some(b"true" | b"false")
    ) {
        return None;
    }
    match (revision, version) {
        (2, 1) | (3, 2) | (4, 4) => {
            legacy_required(dict, trailer, revision, permissions, &user, &owner)
        }
        (5 | 6, 5) if user.len() == 48 && owner.len() == 48 => {
            for (key, bytes) in [(b"/UE".as_slice(), 32), (b"/OE", 32), (b"/Perms", 16)] {
                if pdf_string(dict.get(key)?)?.len() != bytes {
                    return None;
                }
            }
            // An empty owner password can also open R5/R6 documents.
            Some(
                !matches_modern(revision, &user, &[], deadline)?
                    && !matches_modern(revision, &owner, &user, deadline)?,
            )
        }
        _ => None,
    }
}

fn matches_modern(revision: u8, entry: &[u8], user: &[u8], deadline: Instant) -> Option<bool> {
    let input = [&entry[32..40], user].concat();
    let mut digest = hash::<32>(BCRYPT_SHA256_ALG_HANDLE, &input)?.to_vec();
    if revision == 6 {
        // ISO 32000-2 Algorithm 2.B, specialized for an empty password.
        // 287 is the largest possible stopping point for the last-byte test.
        let mut encrypted = [0; 64 * (64 + 48)];
        for round in 1..=287 {
            if Instant::now() >= deadline {
                return None;
            }
            let block = [&digest[..], user].concat();
            let output = &mut encrypted[..block.len() * 64];
            let mut iv = digest[16..32].to_vec();
            cipher(
                BCRYPT_AES_CBC_ALG_HANDLE,
                &digest[..16],
                Some(&mut iv),
                &block.repeat(64),
                output,
            )?;
            let remainder = output[..16].iter().map(|&b| u32::from(b)).sum::<u32>() % 3;
            digest = match remainder {
                0 => hash::<32>(BCRYPT_SHA256_ALG_HANDLE, output)?.to_vec(),
                1 => hash::<48>(BCRYPT_SHA384_ALG_HANDLE, output)?.to_vec(),
                _ => hash::<64>(BCRYPT_SHA512_ALG_HANDLE, output)?.to_vec(),
            };
            if round >= 64 && usize::from(*output.last()?) <= round - 32 {
                break;
            }
        }
    }
    Some(digest[..32] == entry[..32])
}

fn legacy_required(
    dict: &Dict<'_>,
    trailer: &Dict<'_>,
    revision: u8,
    permissions: i32,
    user: &[u8],
    owner: &[u8],
) -> Option<bool> {
    if user.len() != 32 || owner.len() != 32 {
        return None;
    }
    let bits = match dict.get(b"/Length".as_slice()) {
        Some(value) => number::<usize>(value)?,
        None => 40,
    };
    let key_len = match (revision, bits) {
        (2, 40) => 5,
        (3 | 4, 40..=128) if bits % 8 == 0 => bits / 8,
        _ => return None,
    };
    let mut ids = Tokens(trailer.get(b"/ID".as_slice())?);
    if ids.next()? != b"[" {
        return None;
    }
    let id = pdf_string(ids.next()?)?;
    pdf_string(ids.next()?)?;
    if ids.next()? != b"]" {
        return None;
    }
    let mut suffix = [owner, &permissions.to_le_bytes(), &id].concat();
    if revision == 4 && dict.get(b"/EncryptMetadata".as_slice()).copied() == Some(b"false") {
        suffix.extend([0xff; 4]);
    }

    let matches_user = |padded_password: &[u8]| {
        let digest = legacy_key(&[padded_password, &suffix].concat(), revision, key_len)?;
        let key = &digest[..key_len];
        if revision == 2 {
            return Some(rc4(key, &PADDING)? == user);
        }
        let mut encrypted =
            hash::<16>(BCRYPT_MD5_ALG_HANDLE, &[&PADDING[..], &id].concat())?.to_vec();
        for round in 0..20 {
            encrypted = rc4_round(key, round, &encrypted)?;
        }
        Some(encrypted == user[..16])
    };
    if matches_user(&PADDING)? {
        return Some(false);
    }
    let digest = legacy_key(&PADDING, revision, key_len)?;
    let key = &digest[..key_len];
    let mut recovered = owner.to_vec();
    let rounds = if revision == 2 { 1 } else { 20 };
    for round in (0..rounds).rev() {
        recovered = rc4_round(key, round, &recovered)?;
    }
    Some(!matches_user(&recovered)?)
}

fn legacy_key(input: &[u8], revision: u8, key_len: usize) -> Option<[u8; 16]> {
    let mut digest = hash::<16>(BCRYPT_MD5_ALG_HANDLE, input)?;
    if revision >= 3 {
        for _ in 0..50 {
            digest = hash::<16>(BCRYPT_MD5_ALG_HANDLE, &digest[..key_len])?;
        }
    }
    Some(digest)
}

fn rc4_round(key: &[u8], round: u8, input: &[u8]) -> Option<Vec<u8>> {
    let key: Vec<_> = key.iter().map(|byte| byte ^ round).collect();
    rc4(&key, input)
}

fn rc4(key: &[u8], input: &[u8]) -> Option<Vec<u8>> {
    let mut output = vec![0; input.len()];
    cipher(BCRYPT_RC4_ALG_HANDLE, key, None, input, &mut output)?;
    Some(output)
}

fn hash<const N: usize>(algorithm: BCRYPT_ALG_HANDLE, input: &[u8]) -> Option<[u8; N]> {
    let mut output = [0; N];
    unsafe { BCryptHash(algorithm, None, input, &mut output) }
        .is_ok()
        .then_some(output)
}

fn cipher(
    algorithm: BCRYPT_ALG_HANDLE,
    secret: &[u8],
    iv: Option<&mut [u8]>,
    input: &[u8],
    output: &mut [u8],
) -> Option<()> {
    let mut key = Default::default();
    let mut written = 0;
    unsafe {
        if !BCryptGenerateSymmetricKey(algorithm, &mut key, None, secret, 0).is_ok() {
            return None;
        }
        let status = BCryptEncrypt(
            key,
            Some(input),
            None,
            iv,
            Some(output),
            &mut written,
            BCRYPT_FLAGS(0),
        );
        let _ = BCryptDestroyKey(key);
        (status.is_ok() && written as usize == output.len()).then_some(())
    }
}
