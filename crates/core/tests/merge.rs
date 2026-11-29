use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use localpdf_core::{Action, MergePage, Options, doc, plan, run};
use qpdf::{QPdf, QPdfArray, QPdfDictionary, QPdfObjectLike, QPdfScalar};

fn dict(parent: &QPdfDictionary, key: &str) -> QPdfDictionary {
    QPdfDictionary::from(parent.get(key).unwrap())
}

fn array(parent: &QPdfDictionary, key: &str) -> QPdfArray {
    QPdfArray::from(parent.get(key).unwrap())
}

fn indirect(doc: &QPdf) -> QPdfDictionary {
    QPdfDictionary::from(doc.new_dictionary().into_indirect())
}

fn fixture(dir: &Path, name: &str, mark: i64, field_name: &str, font: &str) -> PathBuf {
    let doc = QPdf::empty();
    let root = doc.get_root().unwrap();
    for number in 1..=2 {
        let page = indirect(&doc);
        page.set("/Type", doc.new_name("/Page"));
        page.set("/MediaBox", doc.new_array_from([0, 0, 200, 200].map(|v| doc.new_integer(v).into())));
        page.set("/Rotate", doc.new_integer(mark + 90 * (number - 1)));
        doc.add_page(page, false).unwrap();
    }
    let pages = doc.get_pages().unwrap();

    let outlines = indirect(&doc);
    outlines.set("/Type", doc.new_name("/Outlines"));
    outlines.set("/Count", doc.new_integer(1));
    root.set("/Outlines", &outlines);
    let parent = indirect(&doc);
    parent.set("/Title", doc.new_utf8_string(name));
    parent.set("/Dest", doc.new_array_from([pages[1].as_object().clone(), doc.new_name("/Fit")]));
    parent.set("/Parent", &outlines);
    parent.set("/Count", doc.new_integer(-1));
    outlines.set("/First", &parent);
    outlines.set("/Last", &parent);
    let child = indirect(&doc);
    child.set("/Title", doc.new_utf8_string("First page"));
    child.set("/Parent", &parent);
    parent.set("/First", &child);
    parent.set("/Last", &child);
    let action = doc.new_dictionary();
    action.set("/S", doc.new_name("/GoTo"));
    let destination = doc.new_array_from([
        pages[0].as_object().clone(),
        doc.new_name("/XYZ"),
        doc.new_integer(10).into(),
        doc.new_null(),
        doc.new_null(),
    ]);
    if mark == 0 {
        action.set("/D", doc.new_name("/Chap_E9"));
        root.set("/Dests", doc.new_dictionary_from([("/Chap_E9", destination)]));
    } else {
        action.set("/D", doc.new_string("Start"));
        let leaf =
            doc.new_dictionary_from([("/Names", doc.new_array_from([doc.new_string("Start"), destination.into()]))]);
        let tree = doc.new_dictionary_from([("/Kids", doc.new_array_from([leaf.into()]))]);
        root.set("/Names", doc.new_dictionary_from([("/Dests", tree)]));
    }
    child.set("/A", action);

    let field = indirect(&doc);
    field.set("/T", doc.new_utf8_string(field_name));
    field.set("/FT", doc.new_name("/Tx"));
    field.set("/V", doc.new_utf8_string(name));
    let widgets = doc.new_array();
    for page in &pages {
        let widget = indirect(&doc);
        widget.set("/Subtype", doc.new_name("/Widget"));
        widget.set("/Type", doc.new_name("/Annot"));
        widget.set("/Rect", doc.new_array_from([20, 20, 120, 40].map(|v| doc.new_integer(v).into())));
        widget.set("/Parent", &field);
        widget.set("/P", page);
        page.set("/Annots", doc.new_array_from([widget.as_object().clone()]));
        widgets.push(widget);
    }
    field.set("/Kids", widgets);
    let font = doc.new_dictionary_from([
        ("/Type", doc.new_name("/Font")),
        ("/Subtype", doc.new_name("/Type1")),
        ("/BaseFont", doc.new_name(font)),
    ]);
    let fonts = doc.new_dictionary_from([("/F1", font.into_indirect())]);
    let form = doc.new_dictionary();
    form.set("/Fields", doc.new_array_from([field.as_object().clone()]));
    form.set("/CO", doc.new_array_from([field.into()]));
    form.set("/DR", doc.new_dictionary_from([("/Font", fonts)]));
    form.set("/DA", doc.new_string("/F#31 12 Tf 0 g"));
    form.set("/NeedAppearances", doc.new_bool(true));
    root.set("/AcroForm", form.into_indirect());

    let path = dir.join(name);
    let mut bytes = doc.writer().write_to_memory().unwrap();
    if mark == 0 {
        // The Rust dictionary API only accepts UTF-8 keys. Replace both the key
        // and its use with an equal-length PDF name so xref offsets stay valid.
        let placeholder = b"/Chap_E9";
        let offsets: Vec<_> = bytes
            .windows(placeholder.len())
            .enumerate()
            .filter_map(|(index, name)| (name == placeholder).then_some(index))
            .collect();
        assert_eq!(offsets.len(), 2);
        for index in offsets {
            bytes[index..index + placeholder.len()].copy_from_slice(b"/Chap#E9");
        }
    }
    fs::write(&path, bytes).unwrap();
    path
}

fn page(file: &Path, page: u32) -> MergePage {
    MergePage { file: file.to_owned(), page }
}

fn rotation(page: &QPdfDictionary) -> i64 {
    QPdfScalar::from(page.get("/Rotate").unwrap()).as_i64()
}

fn assert_reference(actual: &impl QPdfObjectLike, expected: &impl QPdfObjectLike) {
    assert!(actual.is_indirect(), "{actual:?}", actual = actual.as_object());
    assert_eq!((actual.get_id(), actual.get_generation()), (expected.get_id(), expected.get_generation()));
}

fn assert_outline(parent: &QPdfDictionary, title: &str, first_page: &QPdfDictionary, second_page: &QPdfDictionary) {
    assert_eq!(parent.get("/Title").unwrap().as_string(), title);
    let destination = array(parent, "/Dest");
    assert_reference(&destination.get(0).unwrap(), second_page);
    assert_eq!(destination.get(1).unwrap().as_name(), "/Fit");
    assert_eq!(QPdfScalar::from(parent.get("/Count").unwrap()).as_i64(), -1);
    let child = dict(parent, "/First");
    assert_reference(&child, &dict(parent, "/Last"));
    assert_reference(&dict(&child, "/Parent"), parent);
    assert!(child.get("/Next").is_none());
    let destination = array(&dict(&child, "/A"), "/D");
    assert_reference(&destination.get(0).unwrap(), first_page);
    assert_eq!(destination.get(1).unwrap().as_name(), "/XYZ");
    assert_eq!(QPdfScalar::from(destination.get(2).unwrap()).as_i64(), 10);
    assert_eq!(destination.get(3).unwrap().get_type(), qpdf::QPdfObjectType::Null);
}

fn assert_field(
    field: &QPdfDictionary,
    fonts: &QPdfDictionary,
    name: &str,
    label: &str,
    font: &str,
    pages: [&QPdfDictionary; 2],
) {
    assert_eq!(field.get("/T").unwrap().as_string(), name);
    assert_eq!(field.get("/FT").unwrap().as_name(), "/Tx");
    assert_eq!(field.get("/V").unwrap().as_string(), label);
    let da = field.get("/DA").unwrap().as_string();
    let font_name = da.split_whitespace().next().unwrap().replace("#31", "1");
    assert_eq!(dict(fonts, &font_name).get("/BaseFont").unwrap().as_name(), font);
    let kids = array(field, "/Kids");
    assert_eq!(kids.len(), pages.len());
    for (page, widget) in pages.into_iter().zip(kids.iter()) {
        assert_reference(&array(page, "/Annots").get(0).unwrap(), &widget);
        let widget = QPdfDictionary::from(widget);
        assert_reference(&dict(&widget, "/P"), page);
        assert_reference(&dict(&widget, "/Parent"), field);
    }
}

fn check_merge(custom: bool) {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "part 2.pdf", 0, "Name", "/Helvetica");
    let b = fixture(dir.path(), "part 10.pdf", 180, if custom { "Name" } else { "Email" }, "/Courier");
    let original_a = fs::read(&a).unwrap();
    let original_b = fs::read(&b).unwrap();
    let plan = plan(Action::Merge, &[b.clone(), a.clone()]).unwrap();
    assert!(plan.needs_input);
    let opts = if custom {
        serde_json::from_value(serde_json::json!({
            "mergeOrder": [
                {"file": b, "page": 2}, {"file": a, "page": 2},
                {"file": b, "page": 1}, {"file": a, "page": 1},
            ],
        }))
        .unwrap()
    } else {
        Options::default()
    };
    let result = run(&plan, &opts, &mut |_| {});
    assert!(result.failures.is_empty(), "{:?}", result.failures);
    let expected = if custom { "part 10-merged.pdf" } else { "part 2-merged.pdf" };
    assert_eq!(result.outputs, [dir.path().join(expected)]);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    assert_eq!(fs::read(a).unwrap(), original_a);
    assert_eq!(fs::read(b).unwrap(), original_b);

    let merged = doc::open(&result.outputs[0], None).unwrap();
    let pages = merged.get_pages().unwrap();
    let rotations: Vec<_> = pages.iter().map(rotation).collect();
    let (a_pages, b_pages) = if custom {
        assert_eq!(rotations, [270, 90, 180, 0]);
        ([&pages[3], &pages[1]], [&pages[2], &pages[0]])
    } else {
        assert_eq!(rotations, [0, 90, 180, 270]);
        ([&pages[0], &pages[1]], [&pages[2], &pages[3]])
    };
    let root = merged.get_root().unwrap();
    let outlines = dict(&root, "/Outlines");
    let first = dict(&outlines, "/First");
    let second = dict(&first, "/Next");
    assert_reference(&dict(&second, "/Prev"), &first);
    assert_reference(&dict(&outlines, "/Last"), &second);
    assert!(second.get("/Next").is_none());
    assert_outline(&first, "part 2.pdf", a_pages[0], a_pages[1]);
    assert_outline(&second, "part 10.pdf", b_pages[0], b_pages[1]);
    let form = dict(&root, "/AcroForm");
    let fonts = dict(&dict(&form, "/DR"), "/Font");
    let fields = array(&form, "/Fields");
    let calculation_order = array(&form, "/CO");
    assert_eq!(fields.len(), 2);
    let fields: Vec<_> = fields.iter().map(QPdfDictionary::from).collect();
    assert_field(&fields[0], &fonts, "Name", "part 2.pdf", "/Helvetica", a_pages);
    let second_name = if custom { "Name_2" } else { "Email" };
    assert_field(&fields[1], &fonts, second_name, "part 10.pdf", "/Courier", b_pages);
    for (field, referenced) in fields.iter().zip(calculation_order.iter()) {
        assert_reference(field, &referenced);
    }
    fields[0].set("/V", merged.new_string("Changed"));
    let written = merged.writer().write_to_memory().unwrap();
    let reopened = QPdf::read_from_memory(written).unwrap();
    let form = dict(&reopened.get_root().unwrap(), "/AcroForm");
    let fields: Vec<_> = array(&form, "/Fields").iter().map(QPdfDictionary::from).collect();
    assert_eq!(fields[0].get("/V").unwrap().as_string(), "Changed");
    assert_eq!(fields[1].get("/V").unwrap().as_string(), "part 10.pdf");
}

#[test]
fn default_merge_preserves_bookmarks_and_form_fields() {
    check_merge(false);
}

#[test]
fn custom_merge_remaps_bookmarks_and_keeps_colliding_fields_independent() {
    check_merge(true);
}

#[test]
fn copied_form_actions_target_their_own_renamed_fields() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "a.pdf", 90, "Name", "/Helvetica");
    let b = fixture(dir.path(), "b.pdf", 180, "Name", "/Helvetica");
    for path in [&a, &b] {
        let source = doc::open(path, None).unwrap();
        let root = source.get_root().unwrap();
        let field = QPdfDictionary::from(array(&dict(&root, "/AcroForm"), "/Fields").get(0).unwrap());
        let widget = QPdfDictionary::from(array(&field, "/Kids").get(0).unwrap());
        let submit = source.new_dictionary();
        submit.set("/S", source.new_name("/SubmitForm"));
        submit.set("/Fields", source.new_array_from([source.new_string("Name.Child"), field.as_object().clone()]));
        field.set("/AA", source.new_dictionary_from([("/K", submit)]));
        let reset = source.new_dictionary();
        reset.set("/S", source.new_name("/ResetForm"));
        reset.set("/Fields", source.new_array_from([source.new_string("Name")]));
        widget.set("/A", &reset);
        source.get_page(0).unwrap().set("/AA", source.new_dictionary_from([("/O", reset.as_object().clone())]));
        let bookmark = dict(&dict(&root, "/Outlines"), "/First");
        dict(&dict(&bookmark, "/First"), "/A").set("/Next", reset);
        fs::write(path, source.writer().write_to_memory().unwrap()).unwrap();
    }

    let plan = plan(Action::Merge, &[a, b]).unwrap();
    let report = run(&plan, &Options::default(), &mut |_| {});
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let merged = doc::open(&report.outputs[0], None).unwrap();
    let root = merged.get_root().unwrap();
    let fields = array(&dict(&root, "/AcroForm"), "/Fields");
    let mut bookmark = dict(&dict(&root, "/Outlines"), "/First");
    for (index, (name, value)) in [("Name", "a.pdf"), ("Name_2", "b.pdf")].into_iter().enumerate() {
        let field = QPdfDictionary::from(fields.get(index).unwrap());
        assert_eq!(field.get("/T").unwrap().as_string(), name);
        assert_eq!(field.get("/V").unwrap().as_string(), value);
        let widget = QPdfDictionary::from(array(&field, "/Kids").get(0).unwrap());
        let page = merged.get_page(2 * index as u32).unwrap();
        let outline_action = dict(&dict(&bookmark, "/First"), "/A");
        for reset in [dict(&widget, "/A"), dict(&outline_action, "/Next"), dict(&dict(&page, "/AA"), "/O")] {
            assert_eq!(array(&reset, "/Fields").get(0).unwrap().as_string(), name);
        }
        let submit_fields = array(&dict(&dict(&field, "/AA"), "/K"), "/Fields");
        assert_eq!(submit_fields.get(0).unwrap().as_string(), format!("{name}.Child"));
        assert_eq!(submit_fields.len(), 2);
        assert_eq!(submit_fields.get(1).unwrap().as_string(), name);
        if index == 0 {
            bookmark = dict(&bookmark, "/Next");
        }
    }
}

#[test]
fn copied_reset_without_fields_stays_with_its_source_without_renaming() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "a.pdf", 90, "Name", "/Helvetica");
    let b = fixture(dir.path(), "b.pdf", 180, "Email", "/Helvetica");
    let source = doc::open(&b, None).unwrap();
    let action = source.new_dictionary();
    action.set("/S", source.new_name("/ResetForm"));
    source
        .get_page(0)
        .unwrap()
        .set("/AA", source.new_dictionary_from([("/O", action)]));
    fs::write(&b, source.writer().write_to_memory().unwrap()).unwrap();

    let output = dir.path().join("merged.pdf");
    doc::merge(&[a, b], &output).unwrap();
    let merged = doc::open(&output, None).unwrap();
    let reset = dict(&dict(&merged.get_page(2).unwrap(), "/AA"), "/O");
    let names: Vec<_> = array(&reset, "/Fields")
        .iter()
        .map(|field| field.as_string())
        .collect();
    assert_eq!(names, ["Email"]);
}

#[test]
fn copied_submit_exclusions_become_includes_for_its_own_fields() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "a.pdf", 90, "Group", "/Helvetica");
    let b = fixture(dir.path(), "b.pdf", 180, "Group", "/Helvetica");
    let source = doc::open(&b, None).unwrap();
    let form = dict(&source.get_root().unwrap(), "/AcroForm");
    let fields = array(&form, "/Fields");
    let group = QPdfDictionary::from(fields.get(0).unwrap());
    let children = source.new_array();
    for name in ["Name", "Phone", "Email"] {
        let child = indirect(&source);
        child.set("/T", source.new_string(name));
        child.set("/Parent", &group);
        children.push(child);
    }
    let name_field = QPdfDictionary::from(children.get(0).unwrap());
    let widgets = array(&group, "/Kids");
    for widget in widgets.iter().map(QPdfDictionary::from) {
        widget.set("/Parent", &name_field);
    }
    name_field.set("/Kids", widgets);
    group.set("/Kids", &children);
    let submit = source.new_dictionary();
    submit.set("/S", source.new_name("/SubmitForm"));
    submit.set("/F", source.new_string("https://example.invalid/form"));
    submit.set("/Flags", source.new_integer(3));
    submit.set(
        "/Fields",
        source.new_array_from([source.new_string("Group.Name"), children.get(1).unwrap()]),
    );
    source
        .get_page(0)
        .unwrap()
        .set("/AA", source.new_dictionary_from([("/O", submit)]));
    let reset = source.new_dictionary();
    reset.set("/S", source.new_name("/ResetForm"));
    reset.set("/Flags", source.new_integer(1));
    let exclude_all = source.new_array_from([source.new_string("Group")]);
    reset.set("/Fields", &exclude_all);
    let empty_submit = source.new_dictionary();
    empty_submit.set("/S", source.new_name("/SubmitForm"));
    empty_submit.set("/F", source.new_string("https://example.invalid/form"));
    empty_submit.set("/Flags", source.new_integer(1));
    empty_submit.set("/Fields", exclude_all);
    reset.set("/Next", empty_submit);
    source
        .get_page(1)
        .unwrap()
        .set("/AA", source.new_dictionary_from([("/O", reset)]));
    fs::write(&b, source.writer().write_to_memory().unwrap()).unwrap();

    let output = dir.path().join("merged.pdf");
    doc::merge(&[a, b], &output).unwrap();
    let merged = doc::open(&output, None).unwrap();
    let submit = dict(&dict(&merged.get_page(2).unwrap(), "/AA"), "/O");
    assert_eq!(QPdfScalar::from(submit.get("/Flags").unwrap()).as_i64(), 2);
    let names: Vec<_> = array(&submit, "/Fields")
        .iter()
        .map(|field| field.as_string())
        .collect();
    assert_eq!(names, ["Group_2.Email"]);
    let reset = dict(&dict(&merged.get_page(3).unwrap(), "/AA"), "/O");
    assert_eq!(QPdfScalar::from(reset.get("/Flags").unwrap()).as_i64(), 0);
    assert!(array(&reset, "/Fields").is_empty());
    let empty_submit = dict(&reset, "/Next");
    assert_eq!(
        QPdfScalar::from(empty_submit.get("/Flags").unwrap()).as_i64(),
        0
    );
    assert!(array(&empty_submit, "/Fields").is_empty());
    assert!(empty_submit.get("/F").unwrap().as_string().is_empty());
}

#[test]
fn copied_submit_with_empty_include_disables_submission() {
    check_copied_submit_include(SubmitInclude::Empty, 0, false);
}

#[test]
fn copied_submit_with_only_unnamed_field_references_disables_submission() {
    check_copied_submit_include(SubmitInclude::UnnamedReference, 0, false);
}

#[test]
fn copied_submit_without_a_matching_source_name_disables_submission() {
    check_copied_submit_include(SubmitInclude::Name("Missing"), 0, false);
    check_copied_submit_include(SubmitInclude::Name("Other"), 0, false);
}

#[test]
fn copied_submit_clears_document_data_flags() {
    // PDF flag bits are numbered from one.
    check_copied_submit_include(SubmitInclude::Name("Name"), (1 << 7) | (1 << 8) | (1 << 13), true);
}

enum SubmitInclude {
    Empty,
    UnnamedReference,
    Name(&'static str),
}

fn check_copied_submit_include(include: SubmitInclude, document_flags: i64, enabled: bool) {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "a.pdf", 90, "Other", "/Helvetica");
    let b = fixture(dir.path(), "b.pdf", 180, "Name", "/Helvetica");
    let source = doc::open(&b, None).unwrap();
    let form = dict(&source.get_root().unwrap(), "/AcroForm");
    let field = QPdfDictionary::from(array(&form, "/Fields").get(0).unwrap());
    let fields = source.new_array();
    match include {
        SubmitInclude::Empty => {}
        SubmitInclude::UnnamedReference => {
            field.remove("/T");
            fields.push(&field);
        }
        SubmitInclude::Name(name) => fields.push(source.new_string(name)),
    }
    let url = "https://example.invalid/form";
    let preserved_flags = 2 | 4;
    let submit = source.new_dictionary();
    submit.set("/S", source.new_name("/SubmitForm"));
    submit.set("/F", source.new_string(url));
    submit.set("/Flags", source.new_integer(preserved_flags | document_flags));
    submit.set("/Fields", fields);
    source
        .get_page(0)
        .unwrap()
        .set("/AA", source.new_dictionary_from([("/O", submit)]));
    fs::write(&b, source.writer().write_to_memory().unwrap()).unwrap();

    let output = dir.path().join("merged.pdf");
    doc::merge(&[a, b], &output).unwrap();
    let merged = doc::open(&output, None).unwrap();
    let submit = dict(&dict(&merged.get_page(2).unwrap(), "/AA"), "/O");
    assert_eq!(submit.get("/F").unwrap().as_string(), if enabled { url } else { "" });
    assert_eq!(QPdfScalar::from(submit.get("/Flags").unwrap()).as_i64(), preserved_flags);
    let fields = array(&submit, "/Fields");
    match include {
        SubmitInclude::Empty => assert!(fields.is_empty()),
        SubmitInclude::UnnamedReference => {
            let form = dict(&merged.get_root().unwrap(), "/AcroForm");
            assert_eq!(fields.len(), 1);
            assert_reference(&fields.get(0).unwrap(), &array(&form, "/Fields").get(1).unwrap());
        }
        SubmitInclude::Name(name) => {
            assert_eq!(fields.len(), 1);
            assert_eq!(fields.get(0).unwrap().as_string(), name);
        }
    }
}

#[test]
fn invalid_merge_orders_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "a.pdf", 0, "Name", "/Helvetica");
    let b = fixture(dir.path(), "b.pdf", 180, "Name", "/Helvetica");
    let plan = plan(Action::Merge, &[b.clone(), a.clone()]).unwrap();
    let valid = [page(&a, 1), page(&a, 2), page(&b, 1)];
    let unknown = dir.path().join("unknown.pdf");
    for order in [
        vec![],
        valid.to_vec(),
        [valid.to_vec(), vec![page(&a, 1)]].concat(),
        [valid.to_vec(), vec![page(&b, 0)]].concat(),
        [valid.to_vec(), vec![page(&b, 3)]].concat(),
        [valid.to_vec(), vec![page(&unknown, 1)]].concat(),
    ] {
        let report = run(&plan, &Options { merge_order: Some(order), ..Options::default() }, &mut |_| {});
        assert!(report.outputs.is_empty());
        assert!(report.failures[0].message.contains("exactly once"));
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn cli_keep_order_keeps_argument_order_and_rejects_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "part 2.pdf", 0, "Name", "/Helvetica");
    let b = fixture(dir.path(), "part 10.pdf", 180, "Name", "/Helvetica");
    let cli = env!("CARGO_BIN_EXE_localpdf-cli");
    let result = Command::new(cli).args(["merge", "--keep-order"]).args([&b, &a]).output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
    let merged = doc::open(&dir.path().join("part 10-merged.pdf"), None).unwrap();
    assert_eq!(merged.get_pages().unwrap().iter().map(rotation).collect::<Vec<_>>(), [180, 270, 0, 90]);
    for args in [vec![&b, &a, &b], vec![&b, &b]] {
        let result = Command::new(cli).args(["merge", "--keep-order"]).args(args).output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("exactly once"));
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn cli_default_merge_keeps_non_adjacent_repeated_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "part 2.pdf", 0, "Name", "/Helvetica");
    let b = fixture(dir.path(), "part 10.pdf", 180, "Name", "/Helvetica");
    let result = Command::new(env!("CARGO_BIN_EXE_localpdf-cli")).arg("merge").args([&a, &b, &a]).output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
    let merged = doc::open(&dir.path().join("part 2-merged.pdf"), None).unwrap();
    assert_eq!(merged.get_pages().unwrap().iter().map(rotation).collect::<Vec<_>>(), [0, 90, 0, 90, 180, 270]);
}

#[test]
fn unsupported_xfa_form_is_reported_without_writing_a_partial_merge() {
    let dir = tempfile::tempdir().unwrap();
    let a = fixture(dir.path(), "a.pdf", 0, "Name", "/Helvetica");
    let b = fixture(dir.path(), "b.pdf", 180, "Name", "/Helvetica");
    let xfa = doc::open(&b, None).unwrap();
    dict(&xfa.get_root().unwrap(), "/AcroForm").set("/XFA", xfa.new_stream(b"<xfa/>"));
    fs::write(&b, xfa.writer().write_to_memory().unwrap()).unwrap();
    let plan = plan(Action::Merge, &[a, b]).unwrap();
    let result = run(&plan, &Options::default(), &mut |_| {});
    assert!(result.outputs.is_empty());
    assert!(result.failures[0].message.contains("Merge failed on b.pdf"));
    assert!(result.failures[0].message.contains("XFA"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
