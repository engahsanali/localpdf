use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use qpdf::{
    ObjectStreamMode, QPdf, QPdfArray, QPdfDictionary, QPdfObject, QPdfObjectLike, QPdfObjectType, QPdfScalar,
    QPdfStream,
};

use super::{engine, open, save};
use crate::{LpError, MergePage, Result, naming};

type ObjectId = (u32, u32);
type PageMap = HashMap<ObjectId, QPdfDictionary>;

pub fn merge(inputs: &[PathBuf], target: &Path) -> Result<u32> {
    merge_impl(inputs, None, Some(target)).map(|(pages, _)| pages)
}

pub(crate) fn merge_selection(inputs: &[PathBuf], order: Option<&[MergePage]>) -> Result<(u32, PathBuf)> {
    merge_impl(inputs, order, None)
}

fn merge_impl(inputs: &[PathBuf], order: Option<&[MergePage]>, target: Option<&Path>) -> Result<(u32, PathBuf)> {
    if inputs.len() < 2 {
        return Err(LpError::Invalid("Select at least two PDFs to merge.".into()));
    }
    let docs = inputs
        .iter()
        .map(|path| {
            open(path, None).map_err(|e| match e {
                LpError::Encrypted(path) => {
                    LpError::MergeFailed { path, reason: "it's password-protected. Unlock it first.".into() }
                }
                LpError::Damaged { path, .. } => {
                    LpError::MergeFailed { path, reason: "it's damaged or not a PDF.".into() }
                }
                other => other,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let pages = docs.iter().map(|src| src.get_pages().map_err(engine)).collect::<Result<Vec<_>>>()?;
    let custom = order.is_some();
    let order = resolve_order(inputs, &pages, order)?;
    let first_file = if custom { order[0].0 } else { 0 };
    let target = target.map_or_else(|| naming::sibling(&inputs[first_file], "merged", "pdf"), Path::to_path_buf);

    // Import annotations only after all target pages exist. Otherwise qpdf can null out
    // forward page references when it imports a widget or a link during add_page.
    let annotations: Vec<Vec<_>> = pages
        .iter()
        .map(|file| {
            file.iter()
                .map(|page| {
                    let annots = array(page, "/Annots");
                    page.remove("/Annots");
                    annots
                })
                .collect()
        })
        .collect();
    let out = QPdf::empty();
    for &(file, page) in &order {
        out.add_page(&pages[file][page], false).map_err(|e| LpError::MergeFailed {
            path: inputs[file].clone(),
            reason: format!("a page couldn't be copied ({e})."),
        })?;
    }
    let mut page_maps: Vec<_> = docs.iter().map(|_| PageMap::new()).collect();
    let mut action_sources = vec![Vec::new(); docs.len()];
    for (&(file, page), new_page) in order.iter().zip(out.get_pages().map_err(engine)?) {
        action_sources[file].extend(new_page.get("/AA"));
        if let Some(annots) = &annotations[file][page] {
            let imported = out.new_array();
            for annot in annots.iter() {
                let copy = import(&out, annot);
                if copy.get_type() == QPdfObjectType::Dictionary {
                    let dict = QPdfDictionary::from(copy.clone());
                    if dict.has("/P") || name(&dict, "/Subtype", "/Widget") {
                        dict.set("/P", &new_page);
                    }
                    action_sources[file].push(dict.into());
                }
                imported.push(copy);
            }
            new_page.set("/Annots", imported);
        }
        page_maps[file].insert(id(&pages[file][page]), new_page);
    }
    let roots = docs.iter().map(root).collect::<Result<Vec<_>>>()?;
    merge_outlines(&out, &roots, &page_maps, &mut action_sources)?;
    merge_forms(&out, inputs, &roots, action_sources)?;
    let version = docs.iter().map(QPdf::get_pdf_version).max().unwrap_or_default();
    save(&out, &target, |w| {
        w.object_stream_mode(ObjectStreamMode::Generate).minimum_pdf_version(&version);
    })?;
    Ok((order.len() as u32, target))
}

fn resolve_order(
    inputs: &[PathBuf],
    pages: &[Vec<QPdfDictionary>],
    custom: Option<&[MergePage]>,
) -> Result<Vec<(usize, usize)>> {
    let Some(custom) = custom else {
        return Ok(pages
            .iter()
            .enumerate()
            .flat_map(|(file, pages)| (0..pages.len()).map(move |page| (file, page)))
            .collect());
    };
    let invalid =
        || LpError::Invalid("Invalid merge order. Include every page of the selected PDFs exactly once.".into());
    if custom.is_empty() || custom.len() != pages.iter().map(Vec::len).sum::<usize>() {
        return Err(invalid());
    }
    let files: HashMap<_, _> = inputs.iter().enumerate().map(|(i, path)| (path, i)).collect();
    let mut seen = HashSet::new();
    custom
        .iter()
        .map(|entry| {
            let file = *files.get(&entry.file).ok_or_else(invalid)?;
            let page = entry.page.checked_sub(1).ok_or_else(invalid)? as usize;
            if page >= pages[file].len() || !seen.insert((file, page)) {
                return Err(invalid());
            }
            Ok((file, page))
        })
        .collect()
}

fn root(doc: &QPdf) -> Result<QPdfDictionary> {
    doc.get_root().ok_or_else(|| LpError::Engine("PDF catalog couldn't be read.".into()))
}

fn id(object: &impl QPdfObjectLike) -> ObjectId {
    (object.get_id(), object.get_generation())
}

fn dictionary(object: Option<QPdfObject>) -> Option<QPdfDictionary> {
    object.filter(|value| value.get_type() == QPdfObjectType::Dictionary).map(QPdfDictionary::from)
}

fn array(dict: &QPdfDictionary, key: &str) -> Option<QPdfArray> {
    dict.get(key).filter(|value| value.get_type() == QPdfObjectType::Array).map(QPdfArray::from)
}

fn name(dict: &QPdfDictionary, key: &str, expected: &str) -> bool {
    dict.get(key).is_some_and(|value| value.get_type() == QPdfObjectType::Name && value.as_name() == expected)
}

fn import(out: &QPdf, object: QPdfObject) -> QPdfObject {
    // qpdf requires an indirect input and reuses the same imported object for each source ID.
    if object.get_type() == QPdfObjectType::Null {
        return out.new_null();
    }
    let indirect = if object.is_indirect() { object } else { object.into_indirect() };
    out.copy_from_foreign(indirect)
}

struct Outline {
    item: QPdfDictionary,
    children: Vec<Outline>,
    open: bool,
}

fn merge_outlines(
    out: &QPdf,
    roots: &[QPdfDictionary],
    pages: &[PageMap],
    action_sources: &mut [Vec<QPdfObject>],
) -> Result<()> {
    let mut items = Vec::new();
    for ((root, pages), actions) in roots.iter().zip(pages).zip(action_sources) {
        if let Some(source) = dictionary(root.get("/Outlines")) {
            items.extend(read_outlines(out, root, &source, pages, &mut HashSet::new(), 0, actions)?);
        }
    }
    if !items.is_empty() {
        let outlines =
            QPdfDictionary::from(out.new_dictionary_from([("/Type", out.new_name("/Outlines"))]).into_indirect());
        let visible = link_outlines(out, &outlines, &items);
        outlines.set("/Count", out.new_integer(visible));
        root(out)?.set("/Outlines", outlines);
    }
    Ok(())
}

fn read_outlines(
    out: &QPdf,
    catalog: &QPdfDictionary,
    parent: &QPdfDictionary,
    pages: &PageMap,
    seen: &mut HashSet<ObjectId>,
    depth: usize,
    actions: &mut Vec<QPdfObject>,
) -> Result<Vec<Outline>> {
    let mut items = Vec::new();
    let mut next = dictionary(parent.get("/First"));
    while let Some(source) = next {
        if depth >= 128 || (source.is_indirect() && !seen.insert(id(&source))) {
            return Err(LpError::Invalid("A PDF has a cyclic or excessively nested bookmark tree.".into()));
        }
        next = dictionary(source.get("/Next"));
        let children = read_outlines(out, catalog, &source, pages, seen, depth + 1, actions)?;
        let action = dictionary(source.get("/A"));
        let go_to = action.as_ref().filter(|action| name(action, "/S", "/GoTo"));
        let destination = source.get("/Dest").or_else(|| go_to.and_then(|action| action.get("/D")));
        let item = QPdfDictionary::from(out.new_dictionary().into_indirect());
        if destination.is_some() || go_to.is_some() {
            let Some(destination) = destination.and_then(|dest| remap_destination(out, catalog, dest, pages)) else {
                // The bookmark has no target in the output. Keep any children that do.
                items.extend(children);
                continue;
            };
            if let Some(action) = go_to {
                let copy = out.new_dictionary();
                // Chained actions are copied as-is. Local named destinations in
                // those chains are outside the bookmark's own target.
                for key in action.keys().into_iter().filter(|key| key != "/D") {
                    if let Some(value) = action.get(&key) {
                        copy.set(&key, import(out, value));
                    }
                }
                copy.set("/D", destination);
                item.set("/A", copy);
            } else {
                item.set("/Dest", destination);
            }
        } else if let Some(action) = action {
            item.set("/A", import(out, action.into()));
        }
        actions.extend(item.get("/A"));
        for key in ["/Title", "/C", "/F"] {
            if let Some(value) = source.get(key) {
                item.set(key, import(out, value));
            }
        }
        let open = source
            .get("/Count")
            .is_some_and(|count| count.get_type() == QPdfObjectType::Integer && QPdfScalar::from(count).as_i64() > 0);
        items.push(Outline { item, children, open });
    }
    Ok(items)
}

fn link_outlines(out: &QPdf, parent: &QPdfDictionary, items: &[Outline]) -> i64 {
    let mut visible = 0;
    if let (Some(first), Some(last)) = (items.first(), items.last()) {
        parent.set("/First", &first.item);
        parent.set("/Last", &last.item);
    }
    for (index, node) in items.iter().enumerate() {
        node.item.set("/Parent", parent);
        if index > 0 {
            node.item.set("/Prev", &items[index - 1].item);
        }
        if let Some(next) = items.get(index + 1) {
            node.item.set("/Next", &next.item);
        }
        let descendants = link_outlines(out, &node.item, &node.children);
        if descendants > 0 {
            node.item.set("/Count", out.new_integer(if node.open { descendants } else { -descendants }));
        }
        visible += 1 + if node.open { descendants } else { 0 };
    }
    visible
}

fn remap_destination(
    out: &QPdf,
    catalog: &QPdfDictionary,
    destination: QPdfObject,
    pages: &PageMap,
) -> Option<QPdfArray> {
    let resolved = match destination.get_type() {
        QPdfObjectType::Name => dictionary(catalog.get("/Dests"))?.get_bytes(&destination.as_name_bytes())?,
        QPdfObjectType::String => {
            let names = dictionary(catalog.get("/Names"))?;
            let tree = dictionary(names.get("/Dests"))?;
            find_destination(tree, &destination.as_binary_string())?
        }
        _ => destination,
    };
    let resolved = if resolved.get_type() == QPdfObjectType::Dictionary {
        QPdfDictionary::from(resolved).get("/D")?
    } else {
        resolved
    };
    if resolved.get_type() != QPdfObjectType::Array {
        return None;
    }
    let destination = QPdfArray::from(resolved);
    let page = pages.get(&id(&destination.get(0)?))?;
    let target = out.new_array();
    target.push(page);
    for operand in destination.iter().skip(1) {
        target.push(import(out, operand));
    }
    Some(target)
}

fn find_destination(tree: QPdfDictionary, key: &[u8]) -> Option<QPdfObject> {
    let mut pending = vec![tree];
    let mut seen = HashSet::new();
    while let Some(node) = pending.pop() {
        if node.is_indirect() && !seen.insert(id(&node)) {
            continue;
        }
        if let Some(entries) = array(&node, "/Names") {
            for index in (0..entries.len()).step_by(2) {
                let name = entries.get(index)?;
                if name.get_type() == QPdfObjectType::String && name.as_binary_string() == key {
                    return entries.get(index + 1);
                }
            }
        }
        if let Some(children) = array(&node, "/Kids") {
            pending.extend(children.iter().filter_map(|child| dictionary(Some(child))));
        }
    }
    None
}

fn merge_forms(
    out: &QPdf,
    inputs: &[PathBuf],
    roots: &[QPdfDictionary],
    action_sources: Vec<Vec<QPdfObject>>,
) -> Result<()> {
    let form = out.new_dictionary();
    let fields = out.new_array();
    let calculation_order = out.new_array();
    let resources = out.new_dictionary();
    let mut used_names = HashSet::new();
    let forms: Vec<_> = roots.iter().map(|root| dictionary(root.get("/AcroForm"))).collect();
    let reserved_names: HashSet<_> = forms
        .iter()
        .flatten()
        .filter_map(|form| array(form, "/Fields"))
        .flat_map(|fields| {
            fields
                .iter()
                .filter_map(|field| dictionary(Some(field)))
                .filter_map(|field| field_name(&field))
                .collect::<Vec<_>>()
        })
        .collect();
    for (index, (source, mut actions)) in forms.iter().zip(action_sources).enumerate() {
        // XFA uses document-wide XML and scripts. The AcroForm fields alone cannot preserve it.
        if source.as_ref().is_some_and(|source| source.has("/XFA")) {
            return Err(LpError::MergeFailed {
                path: inputs[index].clone(),
                reason: "it contains an XFA form. Merging XFA forms isn't supported.".into(),
            });
        }
        let (Some(source), Some(source_fields)) = (
            source,
            source.as_ref().and_then(|source| array(source, "/Fields")),
        ) else {
            rewrite_form_actions(out, actions, &HashMap::new(), &[]);
            continue;
        };
        let aliases = merge_resources(out, source, &resources);
        let mut local_names = HashMap::new();
        let mut copied_fields = Vec::new();
        let mut seen = HashSet::new();
        for field in source_fields.iter().filter_map(|field| dictionary(Some(field))) {
            let original_name = field_name(&field);
            let copy = QPdfDictionary::from(import(out, field.into()));
            if let Some(original) = original_name.as_ref() {
                let unique = local_names.entry(original.clone()).or_insert_with(|| {
                    if used_names.insert(original.clone()) {
                        return original.clone();
                    }
                    (2..)
                        .map(|suffix| format!("{original}_{suffix}"))
                        .find(|candidate| !reserved_names.contains(candidate) && used_names.insert(candidate.clone()))
                        .expect("unbounded field suffixes")
                });
                if unique != original {
                    copy.set("/T", out.new_utf8_string(unique));
                }
            }
            // Materialize document defaults on each root so the other source's defaults
            // cannot change its fields. Keep the field tree and its shared widgets intact.
            for key in ["/DA", "/Q"] {
                if !copy.has(key) {
                    if let Some(value) = source.get(key) {
                        copy.set(key, import(out, value));
                    }
                }
            }
            let mut pending = vec![QPdfDictionary::from(copy.as_object().clone())];
            while let Some(field) = pending.pop() {
                if field.is_indirect() && !seen.insert(id(&field)) {
                    continue;
                }
                if let Some(appearance) = field.get("/DA").filter(|value| value.get_type() == QPdfObjectType::String) {
                    let original = appearance.as_binary_string();
                    let rewritten = rename_resources(&original, &aliases);
                    if rewritten != original {
                        field.set("/DA", out.new_binary_string(rewritten));
                    }
                }
                if field.has("/DR") {
                    field.set("/DR", &resources);
                }
                if let Some(children) = array(&field, "/Kids") {
                    pending.extend(children.iter().filter_map(|child| dictionary(Some(child))));
                }
            }
            actions.push(copy.as_object().clone());
            copied_fields.push((QPdfDictionary::from(copy.as_object().clone()), original_name));
            fields.push(copy);
        }
        if let Some(order) = array(source, "/CO") {
            for field in order.iter() {
                let copy = import(out, field);
                actions.push(copy.clone());
                calculation_order.push(copy);
            }
        }
        local_names.retain(|original, unique| original != unique);
        rewrite_form_actions(out, actions, &local_names, &copied_fields);
        if source
            .get("/NeedAppearances")
            .is_some_and(|value| value.get_type() == QPdfObjectType::Boolean && value.as_bool())
        {
            form.set("/NeedAppearances", out.new_bool(true));
        }
        if !form.has("/DA") {
            if let Some(value) = source.get("/DA").filter(|value| value.get_type() == QPdfObjectType::String) {
                form.set("/DA", out.new_binary_string(rename_resources(&value.as_binary_string(), &aliases)));
            }
        }
    }
    if !fields.is_empty() {
        // Source signatures cannot authenticate a new PDF. Document JavaScript and other
        // catalog-level form integrations are outside the AcroForm field merge.
        form.set("/Fields", fields);
        form.set("/DR", resources);
        if !calculation_order.is_empty() {
            form.set("/CO", calculation_order);
        }
        root(out)?.set("/AcroForm", form.into_indirect());
    }
    Ok(())
}

fn rewrite_form_actions(
    out: &QPdf,
    mut pending: Vec<QPdfObject>,
    names: &HashMap<String, String>,
    source_fields: &[(QPdfDictionary, Option<String>)],
) {
    let mut seen = HashSet::new();
    while let Some(object) = pending.pop() {
        if object.is_indirect() && !seen.insert(id(&object)) {
            continue;
        }
        let dict = match object.get_type() {
            QPdfObjectType::Array => {
                pending.extend(QPdfArray::from(object).iter());
                continue;
            }
            QPdfObjectType::Dictionary => QPdfDictionary::from(object),
            QPdfObjectType::Stream => QPdfStream::from(object).get_dictionary(),
            _ => continue,
        };
        // A widget's page leads back to the shared page tree and other inputs.
        if ["/Page", "/Pages", "/Catalog"].iter().any(|kind| name(&dict, "/Type", kind)) {
            continue;
        }
        let submit = name(&dict, "/S", "/SubmitForm");
        if submit || name(&dict, "/S", "/ResetForm") {
            rewrite_field_scope(out, &dict, names, source_fields, submit);
        }
        // /DR may already point to the shared form resources.
        pending.extend(dict.keys_bytes().iter().filter(|key| *key != b"/DR").filter_map(|key| dict.get_bytes(key)));
    }
}

fn rewrite_field_scope(
    out: &QPdf,
    action: &QPdfDictionary,
    names: &HashMap<String, String>,
    source_fields: &[(QPdfDictionary, Option<String>)],
    submit: bool,
) {
    let fields = array(action, "/Fields");
    let flags = action
        .get("/Flags")
        .filter(|value| value.get_type() == QPdfObjectType::Integer)
        .map_or(0, |value| QPdfScalar::from(value).as_i64());
    const EXCLUDE: i64 = 1;
    // PDF flag bits are numbered from one: IncludeAnnotations, SubmitPDF, EmbedForm.
    const DOCUMENT_DATA: i64 = (1 << 7) | (1 << 8) | (1 << 13);
    let mut cleared_flags = flags & !EXCLUDE;
    if submit {
        cleared_flags &= !DOCUMENT_DATA;
    }
    if cleared_flags != flags {
        action.set("/Flags", out.new_integer(cleared_flags));
    }

    let explicit = fields.as_ref().filter(|_| flags & EXCLUDE == 0);
    let mut excluded_names = HashSet::new();
    let mut excluded_ids = HashSet::new();
    for entry in fields.iter().filter(|_| explicit.is_none()).flat_map(|fields| fields.iter()) {
        if entry.get_type() == QPdfObjectType::String {
            excluded_names.insert(entry.as_string());
        } else if entry.is_indirect() {
            excluded_ids.insert(id(&entry));
        }
    }
    let included = out.new_array();
    let mut field_references = HashMap::new();
    let mut resolvable_names = HashSet::new();
    let mut can_submit = false;
    let mut seen = HashSet::new();
    let mut pending: Vec<_> = source_fields
        .iter()
        .rev()
        .map(|(field, original)| {
            (
                QPdfDictionary::from(field.as_object().clone()),
                original.clone().unwrap_or_default(),
                field_name(field).unwrap_or_default(),
            )
        })
        .collect();
    // List terminal fields so including a parent cannot re-include an excluded child.
    while let Some((field, original, merged)) = pending.pop() {
        if (field.is_indirect() && (!seen.insert(id(&field)) || excluded_ids.contains(&id(&field))))
            || excluded_names.contains(&original)
        {
            continue;
        }
        let children: Vec<_> = array(&field, "/Kids")
            .iter()
            .flat_map(|kids| kids.iter())
            .filter_map(|child| dictionary(Some(child)))
            .filter(|child| {
                child.has("/T") || child.has("/Kids") || !name(child, "/Subtype", "/Widget")
            })
            .collect();
        if explicit.is_some() && field.is_indirect() && !merged.is_empty() {
            field_references.insert(id(&field), merged.clone());
        }
        if children.is_empty() {
            if explicit.is_none() {
                if merged.is_empty() {
                    included.push(&field);
                } else {
                    included.push(out.new_utf8_string(&merged));
                    can_submit = true;
                }
            } else if submit && !merged.is_empty() {
                // PDFium can resolve a group name to its first terminal field.
                resolvable_names.extend(merged.match_indices('.').map(|(i, _)| merged[..i].to_owned()));
                resolvable_names.insert(merged.clone());
            }
        }
        for child in children.into_iter().rev() {
            let partial = field_name(&child).filter(|partial| !partial.is_empty());
            let qualify = |parent: &str| match partial.as_deref() {
                Some(partial) if !parent.is_empty() => format!("{parent}.{partial}"),
                Some(partial) => partial.to_owned(),
                None => parent.to_owned(),
            };
            pending.push((child, qualify(&original), qualify(&merged)));
        }
    }
    if let Some(explicit) = explicit {
        // An Include and an Exclude action may share the same indirect array.
        for entry in explicit.iter() {
            let field = if entry.get_type() == QPdfObjectType::String {
                let field = entry.as_string();
                if submit && field.is_empty() {
                    continue;
                }
                let (root, suffix) = field.split_at(field.find('.').unwrap_or(field.len()));
                Some(names.get(root).map(|unique| format!("{unique}{suffix}")).unwrap_or(field))
            } else if entry.is_indirect() {
                field_references.get(&id(&entry)).cloned()
            } else {
                None
            };
            if let Some(field) = field {
                can_submit |= resolvable_names.contains(&field);
                included.push(out.new_utf8_string(&field));
            } else {
                included.push(entry);
            }
        }
    }
    if submit && !can_submit {
        // PDFium falls back to the whole form when no list entry resolves.
        action.set("/F", out.new_string(""));
    }
    action.set("/Fields", included);
}

fn field_name(field: &QPdfDictionary) -> Option<String> {
    field.get("/T").filter(|value| value.get_type() == QPdfObjectType::String).map(|value| value.as_string())
}

fn merge_resources(out: &QPdf, source: &QPdfDictionary, target: &QPdfDictionary) -> HashMap<Vec<u8>, String> {
    let mut aliases = HashMap::new();
    if let Some(resources) = dictionary(source.get("/DR")) {
        let categories: Vec<_> = resources
            .keys()
            .into_iter()
            .filter_map(|key| dictionary(resources.get(&key)).map(|dict| (key, dict)))
            .collect();
        for (_, entries) in &categories {
            for key in entries.keys() {
                let collision = categories
                    .iter()
                    .any(|(category, _)| dictionary(target.get(category)).is_some_and(|dict| dict.has(&key)));
                if collision && !aliases.contains_key(key.as_bytes()) {
                    let alias = (1..)
                        .map(|suffix| format!("/LocalPDF{suffix}"))
                        .find(|alias| {
                            !aliases.values().any(|value| value == alias)
                                && !categories.iter().any(|(category, entries)| {
                                    entries.has(alias)
                                        || dictionary(target.get(category)).is_some_and(|dict| dict.has(alias))
                                })
                        })
                        .expect("unbounded resource suffixes");
                    aliases.insert(key.as_bytes().to_vec(), alias);
                }
            }
        }
        for (category, entries) in categories {
            let merged = dictionary(target.get(&category)).unwrap_or_else(|| {
                let dict = out.new_dictionary();
                target.set(&category, &dict);
                dict
            });
            for key in entries.keys() {
                if let Some(value) = entries.get(&key) {
                    let name = aliases.get(key.as_bytes()).unwrap_or(&key);
                    merged.set(name, import(out, value));
                }
            }
        }
    }
    aliases
}

fn rename_resources(appearance: &[u8], aliases: &HashMap<Vec<u8>, String>) -> Vec<u8> {
    if aliases.is_empty() {
        return appearance.to_vec();
    }
    // A default appearance is a content fragment (e.g. "/Helv 10 Tf 0 g").
    // Match entire PDF name tokens, including names spelled with #xx escapes.
    let mut result = Vec::with_capacity(appearance.len());
    let mut remaining = appearance;
    while let Some((&first, tail)) = remaining.split_first() {
        let length = match first {
            b'%' => remaining.iter().position(|&byte| matches!(byte, b'\r' | b'\n')).unwrap_or(remaining.len()),
            b'/' => 1 + tail.iter().take_while(|&&byte| !b"\x00\t\n\x0c\r ()<>[]{}/%".contains(&byte)).count(),
            _ => 1,
        };
        let (token, rest) = remaining.split_at(length);
        let alias = (first == b'/')
            .then(|| {
                let mut decoded = Vec::new();
                let mut bytes = token;
                while let Some((&byte, tail)) = bytes.split_first() {
                    if byte == b'#' && tail.len() >= 2 {
                        if let (Some(high), Some(low)) =
                            ((tail[0] as char).to_digit(16), (tail[1] as char).to_digit(16))
                        {
                            decoded.push((high * 16 + low) as u8);
                            bytes = &tail[2..];
                            continue;
                        }
                    }
                    decoded.push(byte);
                    bytes = tail;
                }
                aliases.get(&decoded)
            })
            .flatten();
        result.extend_from_slice(alias.map_or(token, |name| name.as_bytes()));
        remaining = rest;
    }
    result
}
