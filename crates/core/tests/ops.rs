//! End-to-end checks of every action on generated files. PDFium-backed
//! conversions run only when the library is available (LOCALPDF_PDFIUM_DIR
//! or src-tauri/engines), so `cargo test` works on a fresh checkout.

use std::fs;
use std::path::{Path, PathBuf};

use localpdf_core::doc::{self, EmbeddedImage};
use localpdf_core::{plan, run, Action, CompressLevel, ConvertTarget, LpError, Options, SplitMode};
use qpdf::StreamDataMode;

fn photo(w: u32, h: u32) -> EmbeddedImage {
    let mut data = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            data.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, ((x ^ y) & 0xff) as u8]);
        }
    }
    EmbeddedImage { width: w, height: h, channels: 3, data, is_jpeg: false, rotate: 0 }
}

/// A PDF with `pages` photo pages, written into `dir`.
fn make_pdf(dir: &Path, name: &str, pages: usize) -> PathBuf {
    let path = dir.join(name);
    let imgs: Vec<_> = (0..pages).map(|_| photo(1600, 1000)).collect();
    doc::images_to_pdf(&imgs, &path).unwrap();
    path
}

fn page_count(path: &Path) -> u32 {
    doc::inspect(path).unwrap().pages
}

fn go(action: Action, files: &[PathBuf], opts: Options) -> localpdf_core::Report {
    let p = plan(action, files).unwrap();
    run(&p, &opts, &mut |_| {})
}

#[test]
fn merge_split_rotate() {
    let dir = tempfile::tempdir().unwrap();
    let a = make_pdf(dir.path(), "part 2.pdf", 2);
    let b = make_pdf(dir.path(), "part 10.pdf", 3);
    let before_a = fs::read(&a).unwrap();

    assert!(plan(Action::Merge, &[b.clone(), a.clone()]).unwrap().needs_input);
    let r = go(Action::Merge, &[b.clone(), a.clone()], Options::default());
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    // Natural name order: "part 2" before "part 10".
    assert_eq!(r.outputs[0].file_name().unwrap(), "part 2-merged.pdf");
    assert_eq!(page_count(&r.outputs[0]), 5);

    let r = go(
        Action::Split,
        &[r.outputs[0].clone()],
        Options { split_mode: Some(SplitMode::Ranges), ranges: Some("1-2, 4-".into()), ..Default::default() },
    );
    assert_eq!(r.outputs.len(), 2);
    assert_eq!(page_count(&r.outputs[0]), 2);
    assert_eq!(page_count(&r.outputs[1]), 2);

    let r = go(Action::Split, &[b.clone()], Options { split_mode: Some(SplitMode::Each), ..Default::default() });
    let folder = &r.outputs[0];
    assert_eq!(fs::read_dir(folder).unwrap().count(), 3);

    let r = go(Action::Rotate, &[a.clone()], Options { angle: Some(270), ranges: Some("2".into()), ..Default::default() });
    assert!(r.failures.is_empty());
    assert_eq!(page_count(&r.outputs[0]), 2);

    // Originals are never touched.
    assert_eq!(fs::read(&a).unwrap(), before_a);
}

#[test]
fn invalid_ranges_are_reported_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = make_pdf(dir.path(), "a.pdf", 2);
    let r = go(Action::Split, &[a], Options { ranges: Some("3".into()), ..Default::default() });
    assert!(r.outputs.is_empty());
    assert!(r.failures[0].message.contains("page 3 doesn't exist"), "{}", r.failures[0].message);
    assert_eq!(r.failures[0].retry, Some("ranges"));
}

#[test]
fn protect_unlock_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let a = make_pdf(dir.path(), "a.pdf", 1);
    let pw = Options { password: Some("correct horse".into()), ..Default::default() };

    let r = go(Action::Protect, &[a.clone()], pw.clone());
    let locked = r.outputs[0].clone();
    assert!(doc::inspect(&locked).unwrap().needs_password);

    // Every other action refuses it with a clear message.
    let r = go(Action::Compress, &[locked.clone()], Options::default());
    assert!(r.failures[0].message.contains("password-protected"));
    let r = go(Action::Merge, &[a.clone(), locked.clone()], Options::default());
    assert!(r.failures[0].message.contains("Merge failed on a-protected.pdf"));

    let r = go(Action::Unlock, &[locked.clone()], Options { password: Some("nope".into()), ..Default::default() });
    assert_eq!(r.failures[0].retry, Some("password"));

    let r = go(Action::Unlock, &[locked.clone()], pw.clone());
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert!(!doc::inspect(&r.outputs[0]).unwrap().encrypted);

    // Unlock on a file without a password is refused before anything runs.
    assert!(matches!(plan(Action::Unlock, &[a.clone()]), Err(LpError::NotEncrypted(_))));
    // Protecting a protected file asks to unlock first.
    let r = go(Action::Protect, &[locked], pw);
    assert!(r.failures[0].message.contains("already has a password"));
}

#[test]
fn compress_shrinks_photos() {
    let dir = tempfile::tempdir().unwrap();
    let a = make_pdf(dir.path(), "scan.pdf", 2);
    assert!(plan(Action::Compress, &[a.clone()]).unwrap().needs_input);
    let r = go(Action::Compress, &[a.clone()], Options::default());
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    let before = fs::metadata(&a).unwrap().len();
    let after = fs::metadata(&r.outputs[0]).unwrap().len();
    assert!(after * 2 < before, "{before} -> {after}");
    assert_eq!(page_count(&r.outputs[0]), 2);
}

/// Give Light a lossless saving to make, so every preset writes a measurable result.
fn make_uncompressed_pdf(dir: &Path, image: EmbeddedImage) -> PathBuf {
    let path = dir.join("scan.pdf");
    doc::images_to_pdf(&[image], &path).unwrap();
    let doc = doc::open(&path, None).unwrap();
    let mut writer = doc.writer();
    writer.stream_data_mode(StreamDataMode::Uncompress).compress_streams(false);
    fs::write(&path, writer.write_to_memory().unwrap()).unwrap();
    path
}

fn compressed_copy(source: &Path, opts: Options) -> (PathBuf, Vec<String>) {
    let dir = source.parent().unwrap();
    let before = fs::read_dir(dir).unwrap().count();
    let report = go(Action::Compress, &[source.to_path_buf()], opts);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(report.outputs.len(), 1);
    assert_eq!(fs::read_dir(dir).unwrap().count(), before + 1);
    let path = report.outputs.into_iter().next().unwrap();
    assert_eq!(page_count(&path), 1);
    (path, report.notes)
}

#[test]
fn compression_presets_and_fit_pick_the_requested_result() {
    let dir = tempfile::tempdir().unwrap();
    let source = make_uncompressed_pdf(dir.path(), photo(1600, 1000));
    let original = fs::read(&source).unwrap();
    let size = |path: &Path| fs::metadata(path).unwrap().len();
    let preset_size = |level| {
        let (path, _) = compressed_copy(&source, Options { level: Some(level), ..Default::default() });
        size(&path)
    };
    let light = preset_size(CompressLevel::Light);
    let balanced = preset_size(CompressLevel::Balanced);
    let strong = preset_size(CompressLevel::Strong);
    assert!(strong < balanced && balanced < light);

    for (cap, expected) in [(light + 1, light), (light, balanced), (balanced, strong)] {
        let (path, notes) = compressed_copy(&source, Options { max_bytes: Some(cap), ..Default::default() });
        assert_eq!(size(&path), expected);
        assert_eq!(notes.len(), 1, "{notes:?}");
    }

    // Exactly at the cap is not under it.
    let (path, notes) = compressed_copy(&source, Options { max_bytes: Some(strong), ..Default::default() });
    assert_eq!(size(&path), strong);
    assert!(notes.iter().any(|note| note.contains(&format!("still at or above the {strong} bytes limit"))));
    assert_eq!(fs::read(&source).unwrap(), original);
}

#[test]
fn fit_tries_balanced_when_light_saves_too_little() {
    let dir = tempfile::tempdir().unwrap();
    let source = make_uncompressed_pdf(dir.path(), photo(1600, 1000));
    let (light, _) = compressed_copy(&source, Options { level: Some(CompressLevel::Light), ..Default::default() });
    let mut original = fs::read(&light).unwrap();
    let light_size = original.len() as u64;
    // Pad after the cross-reference data so Light can save about 1% by rewriting the PDF.
    let startxref = original.windows(b"startxref".len()).rposition(|w| w == b"startxref").unwrap();
    original.splice(startxref..startxref, std::iter::repeat_n(b'\n', original.len() / 100));
    fs::write(&source, &original).unwrap();
    let cap = original.len() as u64;
    assert!(light_size < cap && light_size * 100 > cap * 97);

    let (balanced, _) = compressed_copy(&source, Options { level: Some(CompressLevel::Balanced), ..Default::default() });
    let balanced_size = fs::metadata(balanced).unwrap().len();
    assert!(balanced_size * 100 < cap * 97);

    let (path, notes) = compressed_copy(&source, Options { max_bytes: Some(cap), ..Default::default() });
    assert_eq!(fs::metadata(path).unwrap().len(), balanced_size);
    assert!(notes.iter().all(|note| !note.contains("still at or above")), "{notes:?}");

    let before = fs::read_dir(dir.path()).unwrap().count();
    let report = go(Action::Compress, &[source], Options { max_bytes: Some(cap + 1), ..Default::default() });
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert!(report.outputs.is_empty());
    assert!(report.notes.iter().any(|note| note.contains("already compact")));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), before);
}

#[test]
fn fit_cap_miss_picks_smallest_even_when_light_wins() {
    let dir = tempfile::tempdir().unwrap();
    // A solid image compresses better with lossless Flate than either JPEG preset.
    let source = make_uncompressed_pdf(
        dir.path(),
        EmbeddedImage { width: 256, height: 256, channels: 3, data: vec![128; 256 * 256 * 3], is_jpeg: false, rotate: 0 },
    );
    let preset_size = |level| {
        let (path, _) = compressed_copy(&source, Options { level: Some(level), ..Default::default() });
        fs::metadata(path).unwrap().len()
    };
    let light = preset_size(CompressLevel::Light);
    assert!(light < preset_size(CompressLevel::Balanced));
    assert!(light < preset_size(CompressLevel::Strong));

    let (path, notes) = compressed_copy(&source, Options { max_bytes: Some(light), ..Default::default() });
    assert_eq!(fs::metadata(path).unwrap().len(), light);
    assert!(notes.iter().any(|note| note.contains("still at or above")), "{notes:?}");
}

#[test]
fn fit_skips_an_already_compact_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = make_pdf(dir.path(), "scan.pdf", 1);
    let (compact, _) = compressed_copy(&source, Options { level: Some(CompressLevel::Strong), ..Default::default() });
    let original = fs::read(&compact).unwrap();

    for (cap, missed) in [(original.len() as u64 + 1, false), (1, true)] {
        let report = go(Action::Compress, &[compact.clone()], Options { max_bytes: Some(cap), ..Default::default() });
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(report.outputs.is_empty());
        assert!(report.notes.iter().any(|note| note.contains("already compact")));
        assert_eq!(report.notes.iter().any(|note| note.contains("still at or above")), missed);
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    assert_eq!(fs::read(&compact).unwrap(), original);
}

#[test]
fn cli_fit_uses_the_email_cap() {
    let dir = tempfile::tempdir().unwrap();
    let source = make_uncompressed_pdf(dir.path(), photo(1600, 1000));
    let (light, _) = compressed_copy(&source, Options { level: Some(CompressLevel::Light), ..Default::default() });
    let cli = || std::process::Command::new(env!("CARGO_BIN_EXE_localpdf-cli"));
    let output = cli().args(["compress", "--fit"]).arg(&source).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let outputs = report["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 1);
    let path = Path::new(outputs[0].as_str().unwrap());
    assert_ne!(path, light);
    assert_eq!(fs::metadata(path).unwrap().len(), fs::metadata(light).unwrap().len());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);

    let conflict = cli().args(["compress", "--fit", "--level", "strong"]).arg(&source).output().unwrap();
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn bad_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.pdf");
    fs::write(&junk, b"definitely not a pdf").unwrap();
    let r = go(Action::Compress, &[junk.clone()], Options::default());
    assert!(r.failures[0].message.contains("damaged"));

    let a = make_pdf(dir.path(), "a.pdf", 1);
    let r = go(Action::Merge, &[a.clone(), junk], Options::default());
    assert!(r.outputs.is_empty());
    assert!(r.failures[0].message.starts_with("Merge failed on junk.pdf"));

    let txt = dir.path().join("notes.txt");
    fs::write(&txt, b"hi").unwrap();
    assert!(matches!(plan(Action::Convert, &[txt]), Err(LpError::Unsupported { .. })));
    assert!(matches!(plan(Action::Merge, &[a.clone()]), Err(LpError::Invalid(_))));

    let img = dir.path().join("pic.png");
    image::RgbImage::new(10, 10).save(&img).unwrap();
    assert!(plan(Action::Convert, &[a, img.clone()]).is_err(), "PDFs and images can't mix");
    assert!(matches!(plan(Action::Rotate, &[img]), Err(LpError::Unsupported { .. })));
}

#[test]
fn images_to_pdf() {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("b.png");
    let jpg = dir.path().join("a.jpg");
    image::RgbaImage::from_pixel(300, 200, image::Rgba([10, 20, 30, 128])).save(&png).unwrap();
    image::RgbImage::from_pixel(200, 300, image::Rgb([200, 30, 30])).save(&jpg).unwrap();

    let p = plan(Action::Convert, &[png.clone(), jpg.clone()]).unwrap();
    assert!(p.needs_input, "several images ask one-or-many");
    let r = run(&p, &Options::default(), &mut |_| {});
    assert_eq!(page_count(&r.outputs[0]), 2);

    let p = plan(Action::Convert, &[png]).unwrap();
    assert!(!p.needs_input, "one image converts in one click");
    let r = run(&p, &Options::default(), &mut |_| {});
    assert_eq!(r.outputs[0].file_name().unwrap(), "b.pdf");
}

fn have_pdfium() -> bool {
    if std::env::var_os("LOCALPDF_PDFIUM_DIR").is_none() {
        let engines = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src-tauri/engines");
        localpdf_core::render::add_search_dir(engines);
    }
    localpdf_core::render::pdfium().is_ok()
}

#[test]
fn pdf_to_images_word_text() {
    if !have_pdfium() {
        eprintln!("PDFium not available; skipping render tests");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let a = make_pdf(dir.path(), "a.pdf", 2);
    let r = go(Action::Convert, &[a.clone()], Options { target: Some(ConvertTarget::Png), dpi: Some(72), ..Default::default() });
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert_eq!(fs::read_dir(&r.outputs[0]).unwrap().count(), 2);

    let r = go(Action::Convert, &[a.clone()], Options { target: Some(ConvertTarget::Docx), ..Default::default() });
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    let docx = fs::read(&r.outputs[0]).unwrap();
    assert_eq!(&docx[..2], b"PK");

    // Image-only pages have no text layer: say so instead of writing an empty file.
    let r = go(Action::Convert, &[a], Options { target: Some(ConvertTarget::Txt), ..Default::default() });
    assert!(r.failures[0].message.contains("no text layer"));
}

fn docx_part(path: &Path, name: &str) -> String {
    let mut zip = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut out = String::new();
    std::io::Read::read_to_string(&mut zip.by_name(name).unwrap(), &mut out).unwrap();
    out
}

/// PDF → Word keeps the document's structure and formatting, not just text.
#[test]
fn pdf_to_word_keeps_formatting() {
    if !have_pdfium() {
        eprintln!("PDFium not available; skipping render tests");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let convert = |name: &str| {
        let src = dir.path().join(name);
        fs::copy(fixtures.join(name), &src).unwrap();
        let r = go(Action::Convert, &[src], Options { target: Some(ConvertTarget::Docx), ..Default::default() });
        assert!(r.failures.is_empty(), "{:?}", r.failures);
        r.outputs[0].clone()
    };

    // Headings, bold/italic/colour runs, bullets, a table and a picture.
    let out = convert("formatted.pdf");
    let doc = docx_part(&out, "word/document.xml");
    assert!(doc.contains("<w:pStyle w:val=\"Heading1\"/>"), "title heading");
    assert!(doc.contains("<w:pStyle w:val=\"Heading2\"/>"), "section headings");
    assert!(doc.contains("<w:b/>") && doc.contains("<w:i/>"), "bold and italic runs");
    assert!(doc.contains("<w:color w:val=\"C02020\"/>"), "coloured run");
    assert_eq!(doc.matches("<w:numPr>").count(), 3, "three bullets");
    assert!(doc.contains("<w:tbl>") && doc.matches("<w:tr>").count() == 4, "4-row table");
    assert!(doc.contains("<w:drawing>"), "picture");
    // A wrapped paragraph stays one paragraph.
    assert!(doc.contains("Operating costs stayed flat, and the team closed the quarter ahead of plan."));

    // Running header and page numbers move to Word's header and footer,
    // two-column pages stay two columns, split paragraphs are rejoined.
    let out = convert("columns.pdf");
    let doc = docx_part(&out, "word/document.xml");
    assert!(docx_part(&out, "word/header1.xml").contains("Acme Corp"));
    assert!(docx_part(&out, "word/footer1.xml").contains("w:instr=\"PAGE\""));
    assert!(!doc.contains("Acme Corp"), "header text left in the body");
    assert!(doc.contains("<w:cols w:num=\"2\""), "two columns");
    assert!(doc.contains("<w:jc w:val=\"both\"/>"), "justified text");
    // "Region 5" breaks from the left column into the right one.
    let region5 = &doc[doc.find("Region 5.").unwrap()..];
    let para = &region5[..region5.find("</w:p>").unwrap()];
    assert!(para.contains("regional offices."), "paragraph split by the column break");
    assert!(doc.contains("<w:gridSpan w:val=\"3\"/>"), "merged table header");
}

#[test]
fn office_to_pdf() {
    if localpdf_core::office::find_soffice().is_none() {
        eprintln!("LibreOffice not available; skipping Office conversion test");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut files = Vec::new();
    for name in ["report.docx", "budget.xlsx", "slides.pptx"] {
        let p = dir.path().join(name);
        fs::copy(fixtures.join(name), &p).unwrap();
        files.push(p);
    }
    let p = plan(Action::Convert, &files).unwrap();
    assert!(!p.needs_input, "Office files convert in one click");
    let r = run(&p, &Options::default(), &mut |_| {});
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert_eq!(r.outputs.len(), 3);
    for out in &r.outputs {
        assert!(page_count(out) >= 1, "{} has no pages", out.display());
    }
    // slides.pptx has two slides.
    assert_eq!(page_count(&dir.path().join("slides.pdf")), 2);
}
