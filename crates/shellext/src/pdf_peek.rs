//! Bounded PDF metadata reader for Explorer. It never opens pages or decrypts
//! document content. A trailer's /Encrypt only indicates encryption, so the
//! Standard handler's validation entries must also reject the empty password.
//!
//! Unsupported layouts, handlers and read errors are unknown (commands stay
//! visible). This can miss hiding a command for a valid PDF, e.g. a large xref
//! or incremental update. It is not a PDF validator: a damaged file with
//! plausible metadata, or a file changed during the peek, can be classified
//! from metadata that no longer describes an openable document.

mod password;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, Prefix};
use std::time::Instant;

use flate2::read::ZlibDecoder;
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FLAG_OPEN_REPARSE_POINT,
};

const MAX_TAIL: usize = 64 * 1024;
const MAX_OBJECT: usize = 4 * 1024;
const MAX_XREF: usize = 256 * 1024;

/// Some(true) means a nonempty password is required. None means unknown.
pub fn needs_password(path: &Path, deadline: Instant) -> Option<bool> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    if components.next()? != Component::RootDir {
        return None;
    }
    let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    const DRIVE_FIXED: u32 = 3;
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
        return None;
    }
    // Skip cloud placeholders and redirected paths before opening contents.
    let mut current = Path::new(prefix.as_os_str()).join("\\");
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        current.push(name);
        if Instant::now() >= deadline || unsafe_attributes(&current.symlink_metadata().ok()?) {
            return None;
        }
    }
    let mut file = File::options()
        .read(true)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL).0)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || unsafe_attributes(&metadata) {
        return None;
    }
    let result = peek(&mut file, metadata.len(), deadline)?;
    (Instant::now() < deadline).then_some(result)
}

fn unsafe_attributes(metadata: &std::fs::Metadata) -> bool {
    let skip = FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    metadata.file_attributes() & skip.0 != 0
}

fn peek(file: &mut (impl Read + Seek), len: u64, deadline: Instant) -> Option<bool> {
    let mut header = [0; 5];
    file.read_exact(&mut header).ok()?;
    if &header != b"%PDF-" || Instant::now() >= deadline {
        return None;
    }
    let tail_len = len.min(MAX_TAIL as u64) as usize;
    let tail_start = len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail = vec![0; tail_len];
    file.read_exact(&mut tail).ok()?;
    if Instant::now() >= deadline {
        return None;
    }
    let tail = trim_end(&tail);
    let end = tail.strip_suffix(b"%%EOF")?;
    let startxref = end.windows(9).rposition(|bytes| bytes == b"startxref")?;
    let offset: u64 = number(trim_space(&end[startxref + 9..]))?;
    let xref = end.get(usize::try_from(offset.checked_sub(tail_start)?).ok()?..startxref)?;
    let mut tokens = Tokens(xref);
    let first = tokens.next()?;
    let (trailer, table) = if first == b"xref" {
        let rows = tokens;
        loop {
            if tokens.next()? == b"trailer" {
                break;
            }
        }
        (tokens.dict(0)?, Some(rows))
    } else {
        parse_obj_header(first, &mut tokens)?;
        let dict = tokens.dict(0)?;
        if *dict.get(b"/Type".as_slice())? != b"/XRef" {
            return None;
        }
        (dict, None)
    };
    if trailer.contains_key(b"/Prev".as_slice()) || trailer.contains_key(b"/XRefStm".as_slice()) {
        return None;
    }
    let root = reference(trailer.get(b"/Root".as_slice())?)?;
    let encrypt = trailer.get(b"/Encrypt".as_slice()).copied();
    let (object, generation) = match encrypt {
        None | Some(b"null") => root,
        Some(encrypt) => reference(encrypt)?,
    };
    let object_offset = match table {
        Some(rows) => table_offset(rows, object, generation)?,
        None => stream_offset(tokens, &trailer, object, generation)?,
    };
    if object_offset >= offset || Instant::now() >= deadline {
        return None;
    }
    file.seek(SeekFrom::Start(object_offset)).ok()?;
    let mut bytes = vec![0; (offset - object_offset).min(MAX_OBJECT as u64) as usize];
    file.read_exact(&mut bytes).ok()?;
    let mut tokens = Tokens(&bytes);
    let first = tokens.next()?;
    if parse_obj_header(first, &mut tokens)? != (object, generation) {
        return None;
    }
    let dict = tokens.dict(0)?;
    if tokens.next()? != b"endobj" {
        return None;
    }
    match encrypt {
        None | Some(b"null") => {
            // Require the xref to resolve /Root to a catalog. Compressed
            // catalogs are unsupported by this bounded metadata reader.
            if dict.get(b"/Type".as_slice()).copied() != Some(b"/Catalog") {
                return None;
            }
            reference(dict.get(b"/Pages".as_slice())?)?;
            Some(false)
        }
        Some(_) => password::required(&dict, &trailer, deadline),
    }
}

fn table_offset(mut rows: Tokens<'_>, object: usize, generation: u64) -> Option<u64> {
    loop {
        let first: usize = number(rows.next()?)?;
        let count: usize = number(rows.next()?)?;
        for index in 0..count {
            let offset = rows.next()?;
            let entry_generation = rows.next()?;
            let status = rows.next()?;
            if first.checked_add(index)? == object {
                return (status == b"n" && number::<u64>(entry_generation)? == generation)
                    .then(|| number(offset))?;
            }
            if !matches!(status, b"n" | b"f") {
                return None;
            }
        }
    }
}

fn stream_offset(
    mut tokens: Tokens<'_>,
    dict: &Dict<'_>,
    object: usize,
    generation: u64,
) -> Option<u64> {
    let widths: [usize; 3] = numbers(dict.get(b"/W".as_slice())?)?.try_into().ok()?;
    if widths.iter().any(|&width| width > 8) {
        return None;
    }
    let row_len = widths.iter().sum::<usize>();
    if row_len == 0 || tokens.next()? != b"stream" {
        return None;
    }
    let stream = tokens
        .0
        .strip_prefix(b"\r\n")
        .or_else(|| tokens.0.strip_prefix(b"\n"))?;
    let length: usize = number(dict.get(b"/Length".as_slice())?)?;
    let data = stream.get(..length)?;
    let mut end = Tokens(stream.get(length..)?);
    if end.next()? != b"endstream" || end.next()? != b"endobj" {
        return None;
    }
    let mut decoded = Vec::new();
    let predictor = match dict.get(b"/DecodeParms".as_slice()) {
        Some(params) if *params != b"null" => {
            let params = Tokens(params).dict(0)?;
            if number::<usize>(params.get(b"/Columns".as_slice())?)? != row_len
                || params.contains_key(b"/Colors".as_slice())
                || params.contains_key(b"/BitsPerComponent".as_slice())
            {
                return None;
            }
            number::<u8>(params.get(b"/Predictor".as_slice())?)?
        }
        _ => 1,
    };
    let data = match dict.get(b"/Filter".as_slice()).copied() {
        None if predictor == 1 => data,
        Some(b"/FlateDecode") => {
            ZlibDecoder::new(data)
                .take(MAX_XREF as u64 + 1)
                .read_to_end(&mut decoded)
                .ok()?;
            if decoded.len() > MAX_XREF {
                return None;
            }
            &decoded
        }
        _ => return None,
    };
    let index = match dict.get(b"/Index".as_slice()) {
        Some(array) => numbers(array)?,
        None => vec![0, number(dict.get(b"/Size".as_slice())?)?],
    };
    if index.len() % 2 != 0 {
        return None;
    }
    let mut preceding = 0usize;
    let mut row = None;
    for pair in index.chunks_exact(2) {
        let [first, count] = [pair[0], pair[1]];
        if let Some(relative) = object.checked_sub(first).filter(|&index| index < count) {
            row = Some(preceding.checked_add(relative)?);
            break;
        }
        preceding = preceding.checked_add(count)?;
    }
    let row = row?;
    let mut reconstructed = [0u8; 24];
    let entry = match predictor {
        1 => data.get(row.checked_mul(row_len)?..)?.get(..row_len)?,
        // PNG Up predictor, emitted by qpdf's xref stream writer.
        12 => {
            let stride = row_len + 1;
            let end = row.checked_add(1)?.checked_mul(stride)?;
            for encoded in data.get(..end)?.chunks_exact(stride) {
                if encoded[0] != 2 {
                    return None;
                }
                for (value, delta) in reconstructed.iter_mut().zip(&encoded[1..]) {
                    *value = value.wrapping_add(*delta);
                }
            }
            &reconstructed[..row_len]
        }
        _ => return None,
    };
    let mut entry = entry;
    let mut field = |width| {
        let (bytes, rest) = entry.split_at(width);
        entry = rest;
        bytes
            .iter()
            .fold(0u64, |value, &byte| (value << 8) | u64::from(byte))
    };
    let kind = if widths[0] == 0 { 1 } else { field(widths[0]) };
    let offset = field(widths[1]);
    (kind == 1 && field(widths[2]) == generation).then_some(offset)
}

type Dict<'a> = BTreeMap<&'a [u8], &'a [u8]>;

fn number<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn numbers(bytes: &[u8]) -> Option<Vec<usize>> {
    let mut tokens = Tokens(bytes);
    if tokens.next()? != b"[" {
        return None;
    }
    let mut values = Vec::new();
    loop {
        let token = tokens.next()?;
        if token == b"]" {
            return Some(values);
        }
        values.push(number(token)?);
    }
}

fn reference(bytes: &[u8]) -> Option<(usize, u64)> {
    let mut tokens = Tokens(bytes);
    let object = number(tokens.next()?)?;
    let generation = number(tokens.next()?)?;
    (tokens.next()? == b"R").then_some((object, generation))
}

fn parse_obj_header(first: &[u8], tokens: &mut Tokens<'_>) -> Option<(usize, u64)> {
    let object = number(first)?;
    let generation = number(tokens.next()?)?;
    (tokens.next()? == b"obj").then_some((object, generation))
}

#[derive(Clone, Copy)]
struct Tokens<'a>(&'a [u8]);

fn space(byte: u8) -> bool {
    matches!(byte, 0 | b'\t' | b'\n' | 12 | b'\r' | b' ')
}

fn trim_space(bytes: &[u8]) -> &[u8] {
    trim_end(trim_start(bytes))
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .rposition(|&byte| !space(byte))
        .map_or(&[], |end| &bytes[..=end])
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .position(|&byte| !space(byte))
        .map_or(&[], |start| &bytes[start..])
}

fn delimiter(byte: u8) -> bool {
    space(byte) || b"()<>[]{}/%".contains(&byte)
}

impl<'a> Tokens<'a> {
    fn skip_space(&mut self) {
        loop {
            self.0 = trim_start(self.0);
            if !self.0.starts_with(b"%") {
                return;
            }
            self.0 = self
                .0
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'))
                .map_or(&[], |index| &self.0[index..]);
        }
    }

    fn next(&mut self) -> Option<&'a [u8]> {
        self.skip_space();
        let len = match *self.0.first()? {
            b'<' if self.0.starts_with(b"<<") => 2,
            b'>' if self.0.starts_with(b">>") => 2,
            b'<' => self.0.iter().position(|&byte| byte == b'>')? + 1,
            b'(' => {
                let mut depth = 1;
                let mut index = 1;
                loop {
                    match *self.0.get(index)? {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        b'\\' => index += 1,
                        _ => {}
                    }
                    index += 1;
                    if depth == 0 {
                        break index;
                    }
                }
            }
            b'[' | b']' => 1,
            first if !delimiter(first) || first == b'/' => self.0[1..]
                .iter()
                .position(|&byte| delimiter(byte))
                .map_or(self.0.len(), |index| index + 1),
            _ => return None,
        };
        let (value, rest) = self.0.split_at(len);
        self.0 = rest;
        Some(value)
    }

    fn dict(&mut self, depth: u8) -> Option<Dict<'a>> {
        if depth > 8 || self.next()? != b"<<" {
            return None;
        }
        let mut dict = Dict::new();
        loop {
            let key = self.next()?;
            if key == b">>" {
                return Some(dict);
            }
            // Escaped names are uncommon. Reject rather than miss /Encr#79pt.
            if !key.starts_with(b"/")
                || key.contains(&b'#')
                || dict.insert(key, self.value(depth + 1)?).is_some()
            {
                return None;
            }
        }
    }

    fn value(&mut self, depth: u8) -> Option<&'a [u8]> {
        if depth > 8 {
            return None;
        }
        self.skip_space();
        let start = self.0;
        match self.next()? {
            b"<<" => {
                self.0 = start;
                self.dict(depth)?;
            }
            b"[" => loop {
                let mut lookahead = *self;
                if lookahead.next()? == b"]" {
                    *self = lookahead;
                    break;
                }
                self.value(depth + 1)?;
            },
            b"]" | b">>" => return None,
            token if number::<usize>(token).is_some() => {
                let mut lookahead = *self;
                if lookahead.next().and_then(number::<u64>).is_some()
                    && lookahead.next() == Some(b"R")
                {
                    *self = lookahead;
                }
            }
            _ => {}
        }
        Some(&start[..start.len() - self.0.len()])
    }
}

fn pdf_string(bytes: &[u8]) -> Option<Vec<u8>> {
    if let Some(literal) = bytes
        .strip_prefix(b"(")
        .and_then(|bytes| bytes.strip_suffix(b")"))
    {
        return literal_string(literal);
    }
    let mut digits = bytes
        .strip_prefix(b"<")?
        .strip_suffix(b">")?
        .iter()
        .copied()
        .filter(|&byte| !space(byte));
    let mut decoded = Vec::new();
    while let Some(high) = digits.next() {
        let high = char::from(high).to_digit(16)? as u8;
        let low = match digits.next() {
            Some(byte) => char::from(byte).to_digit(16)? as u8,
            None => 0,
        };
        decoded.push((high << 4) | low);
    }
    Some(decoded)
}

fn literal_string(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = bytes.iter().copied().peekable();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        let value = match byte {
            b'\r' => {
                bytes.next_if_eq(&b'\n');
                b'\n'
            }
            b'\\' => match bytes.next()? {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'b' => 8,
                b'f' => 12,
                b'\r' => {
                    bytes.next_if_eq(&b'\n');
                    continue;
                }
                b'\n' => continue,
                first @ b'0'..=b'7' => {
                    let mut octal = first - b'0';
                    for _ in 0..2 {
                        let Some(digit) = bytes.next_if(|byte| matches!(byte, b'0'..=b'7')) else {
                            break;
                        };
                        octal = (octal << 3) | (digit - b'0');
                    }
                    octal
                }
                byte => byte,
            },
            byte => byte,
        };
        decoded.push(value);
    }
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Cursor, time::Duration};

    fn inspect(bytes: &[u8]) -> Option<bool> {
        peek(
            &mut Cursor::new(bytes),
            bytes.len() as u64,
            Instant::now() + Duration::from_secs(1),
        )
    }

    #[test]
    fn password_state_matches_qpdf_on_real_pdfs() {
        // Generated with qpdf from an empty document. r6-* covers both
        // traditional trailers and qpdf's Flate/PNG-Up cross-reference streams.
        for (file, bytes, required) in [
            (
                "plain",
                &include_bytes!("../tests/fixtures/plain.pdf")[..],
                false,
            ),
            (
                "r2-user",
                &include_bytes!("../tests/fixtures/r2-user.pdf")[..],
                true,
            ),
            (
                "r3-owner",
                &include_bytes!("../tests/fixtures/r3-owner.pdf")[..],
                false,
            ),
            (
                "r4-user",
                &include_bytes!("../tests/fixtures/r4-user.pdf")[..],
                true,
            ),
            (
                "r6-user",
                &include_bytes!("../tests/fixtures/r6-user.pdf")[..],
                true,
            ),
            (
                "r6-owner",
                &include_bytes!("../tests/fixtures/r6-owner.pdf")[..],
                false,
            ),
            (
                "r6-empty-owner",
                &include_bytes!("../tests/fixtures/r6-empty-owner.pdf")[..],
                false,
            ),
        ] {
            assert_eq!(inspect(bytes), Some(required), "{file}");
        }
    }

    #[test]
    fn misleading_encrypt_names_do_not_mark_an_unencrypted_trailer() {
        let plain = include_bytes!("../tests/fixtures/plain.pdf");
        let trailer = find_text(plain, b"trailer <<") + b"trailer <<".len();
        let mut pdf = plain.to_vec();
        pdf.splice(trailer..trailer, b" /Note (a nested (string) with /Encrypt) /Info << /Encrypt 5 0 R >>".iter().copied());
        assert_eq!(inspect(&pdf), Some(false));
    }

    fn find_text(bytes: &[u8], pattern: &[u8]) -> usize {
        bytes.windows(pattern.len()).position(|part| part == pattern).unwrap()
    }

    #[test]
    fn dangling_or_non_catalog_root_is_unknown() {
        let plain = include_bytes!("../tests/fixtures/plain.pdf");
        for root in [b'2', b'9'] {
            let mut pdf = plain.to_vec();
            pdf[find_text(plain, b"/Root 1") + b"/Root ".len()] = root;
            assert_eq!(inspect(&pdf), None);
        }
    }

    #[test]
    fn modern_password_checks_require_integer_permissions() {
        let fixture = include_bytes!("../tests/fixtures/r6-user.pdf");
        let start = find_text(fixture, b"<< /CF");
        let dict = Tokens(&fixture[start..]).dict(0).unwrap();
        let trailer = Dict::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        for revision in [b"5", b"6"] {
            let mut dict = dict.clone();
            dict.insert(b"/R", revision);
            assert!(password::required(&dict, &trailer, deadline).is_some());
            dict.remove(b"/P".as_slice());
            assert_eq!(password::required(&dict, &trailer, deadline), None);
            dict.insert(b"/P", b"-1340.0");
            assert_eq!(password::required(&dict, &trailer, deadline), None);
        }
    }

    #[test]
    fn malformed_or_over_budget_metadata_is_unknown() {
        let plain = include_bytes!("../tests/fixtures/plain.pdf");
        let trailer = find_text(plain, b"trailer <<") + b"trailer <<".len();
        for entry in [
            " /Prev 10",
            " /Encr#79pt 2 0 R",
            " /Encrypt 2 0 R",
            " /Encrypt 2 0 R /Encrypt 3 0 R",
        ] {
            let mut pdf = plain.to_vec();
            pdf.splice(trailer..trailer, entry.bytes());
            assert_eq!(inspect(&pdf), None, "{entry}");
        }
        assert_eq!(inspect(&plain[..plain.len() - 8]), None);
        let mut large = plain.to_vec();
        large.extend(vec![b' '; MAX_TAIL]);
        assert_eq!(inspect(&large), None);
        assert_eq!(
            peek(&mut Cursor::new(plain), plain.len() as u64, Instant::now()),
            None
        );
    }

    #[test]
    fn tail_offsets_are_absolute_even_when_tail_starts_with_whitespace() {
        let mut pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec();
        pdf.resize(MAX_TAIL + 500, b' ');
        let xref = pdf.len();
        pdf.extend(
            format!(
            "xref\n0 2\n0000000000 65535 f \n0000000009 00000 n \ntrailer\n<< /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        )
            .bytes(),
        );
        assert_eq!(inspect(&pdf), Some(false));
    }
}
