//! GlassPress cleanup — metadata stripping, per-page resource cleanup,
//! object sweep, stream deduplication and stream recompression.

use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use std::collections::{HashMap, HashSet};

use super::{CompressOptions, Report};

fn method(id: &'static str, name: &'static str, stage: u8) -> super::MethodReport {
    super::MethodReport { id, name, stage }
}

fn with_page_dict<F: FnOnce(&mut Dictionary)>(doc: &mut Document, pid: ObjectId, f: F) {
    if let Some(obj) = doc.objects.get_mut(&pid) {
        if let Ok(d) = obj.as_dict_mut() {
            f(d);
        }
    }
}

fn resolve_dict(doc: &Document, obj: &Object) -> Option<Dictionary> {
    match obj {
        Object::Reference(id) => doc
            .objects
            .get(id)
            .and_then(|o| o.as_dict().ok())
            .cloned(),
        other => other.as_dict().ok().cloned(),
    }
}

fn is_js_action(doc: &Document, obj: &Object) -> bool {
    let action = match obj {
        Object::Reference(id) => doc.objects.get(id),
        other => Some(other),
    };
    matches!(action, Some(Object::Dictionary(d)) if matches!(d.get(b"S"), Ok(Object::Name(n)) if n.as_slice() == b"JavaScript"))
}

// ---------------------------------------------------------------------------
// Stage 1 · Document metadata & structure stripping
// ---------------------------------------------------------------------------

pub fn strip_document_metadata(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    let Some(cid) = super::catalog_id(doc) else {
        return;
    };
    let Some(mut cat) = doc
        .objects
        .get(&cid)
        .and_then(|o| o.as_dict().ok())
        .cloned()
    else {
        return;
    };

    // ── /Info dictionary: granular strips first, then the whole dictionary ──
    let info_id = match doc.trailer.get(b"Info") {
        Ok(Object::Reference(id)) => Some(*id),
        _ => None,
    };
    if let Some(info_id) = info_id {
        if let Some(info_obj) = doc.objects.get_mut(&info_id) {
            if let Ok(dict) = info_obj.as_dict_mut() {
                let groups: &[(&str, &str, &[&[u8]])] = &[
                    (
                        "strip-title-author",
                        "Strip Title / Author metadata",
                        &[
                            b"Title".as_slice(),
                            b"Author".as_slice(),
                            b"Subject".as_slice(),
                            b"Keywords".as_slice(),
                        ],
                    ),
                    (
                        "strip-producer-creator",
                        "Strip Producer / Creator strings",
                        &[b"Creator".as_slice(), b"Producer".as_slice()],
                    ),
                    (
                        "strip-dates",
                        "Strip creation / modification dates",
                        &[b"CreationDate".as_slice(), b"ModDate".as_slice()],
                    ),
                ];
                for (id, name, keys) in groups {
                    if !opts.enabled(id) {
                        continue;
                    }
                    let mut changed = false;
                    for key in keys.iter() {
                        if dict.remove(key).is_some() {
                            changed = true;
                        }
                    }
                    if changed {
                        report.apply(method(id, name, 1));
                    }
                }
            }
        }
        if opts.enabled("strip-info-dict") {
            doc.objects.remove(&info_id);
            doc.trailer.remove(b"Info");
            report.apply(method("strip-info-dict", "Strip /Info dictionary", 1));
        }
    }

    // ── trailer /ID ──
    if opts.enabled("strip-doc-id") && doc.trailer.remove(b"ID").is_some() {
        report.apply(method("strip-doc-id", "Strip trailer /ID pair", 1));
    }

    // ── catalog entries that are pure metadata / structure ──
    let catalog_entries: &[(&[u8], &str, &str)] = &[
        (b"Metadata", "strip-xmp-metadata", "Strip XMP metadata"),
        (b"PageLabels", "strip-page-labels", "Strip /PageLabels"),
        (b"StructTreeRoot", "strip-struct-tree", "Strip /StructTreeRoot"),
        (b"MarkInfo", "strip-mark-info", "Strip /MarkInfo"),
        (b"Lang", "strip-lang", "Strip /Lang"),
        (b"ViewerPreferences", "strip-viewer-prefs", "Strip /ViewerPreferences"),
        (b"Collection", "strip-collection", "Strip /Collection"),
        (b"EmbeddedFiles", "strip-embedded-files", "Strip /EmbeddedFiles"),
        (b"DXPDoc", "strip-editor-tags", "Strip editor DSI / XMP tags"),
        (b"OCProperties", "strip-optional-content", "Strip optional content (OCG)"),
    ];
    for (key, id, name) in catalog_entries {
        if !opts.enabled(id) {
            continue;
        }
        if cat.remove(key).is_some() {
            report.apply(method(id, name, 1));
        }
    }

    // /AcroForm: only strip when no visible Widget annotations rely on it,
    // unless the user explicitly forced strip-acroform = true in overrides.
    if opts.enabled("strip-acroform") && cat.get(b"AcroForm").is_ok() {
        let explicit = opts.overrides.get("strip-acroform").copied().unwrap_or(false);
        let has_widgets = has_widget_annotations(doc);
        if (explicit || !has_widgets) && cat.remove(b"AcroForm").is_some() {
            report.apply(method("strip-acroform", "Strip /AcroForm", 1));
        }
    }

    // Remove /Linearized hint dictionaries if present.
    if opts.enabled("strip-linearization") {
        let lin_ids: Vec<ObjectId> = doc
            .objects
            .iter()
            .filter_map(|(id, obj)| match obj {
                Object::Dictionary(d) if d.get(b"Linearized").is_ok() => Some(*id),
                _ => None,
            })
            .collect();
        if !lin_ids.is_empty() {
            for id in lin_ids {
                doc.objects.remove(&id);
            }
            report.apply(method(
                "strip-linearization",
                "Strip linearization dictionary",
                1,
            ));
        }
    }

    // ── /EmbeddedFiles inside the /Names dictionary ──
    if opts.enabled("strip-embedded-files") {
        let names_id = match cat.get(b"Names") {
            Ok(Object::Reference(id)) => Some(*id),
            _ => None,
        };
        if let Some(nid) = names_id {
            let mut ef_id: Option<ObjectId> = None;
            if let Some(obj) = doc.objects.get_mut(&nid) {
                if let Ok(d) = obj.as_dict_mut() {
                    if let Ok(Object::Reference(ef)) = d.get(b"EmbeddedFiles") {
                        ef_id = Some(*ef);
                        d.remove(b"EmbeddedFiles");
                    }
                }
            }
            if let Some(ef) = ef_id {
                doc.objects.remove(&ef);
                report.apply(method("strip-embedded-files", "Strip /EmbeddedFiles", 1));
            }
        }
    }

    // ── embedded JavaScript: catalog /AA, /OpenAction, /Names /JavaScript ──
    if opts.enabled("strip-javascript") {
        let mut removed = false;
        let open_action = cat.get(b"OpenAction").ok().cloned();
        if let Some(oa) = open_action {
            if is_js_action(doc, &oa) && cat.remove(b"OpenAction").is_some() {
                removed = true;
            }
        }
        if cat.remove(b"AA").is_some() {
            removed = true;
        }
        let names_id = match cat.get(b"Names") {
            Ok(Object::Reference(id)) => Some(*id),
            _ => None,
        };
        if let Some(nid) = names_id {
            if let Some(obj) = doc.objects.get_mut(&nid) {
                if let Ok(d) = obj.as_dict_mut() {
                    if d.remove(b"JavaScript").is_some() {
                        removed = true;
                    }
                }
            }
        }
        if removed {
            report.apply(method("strip-javascript", "Strip embedded JavaScript", 1));
        }
    }

    // Remove /msxpdf:bookmarks or other non-standard dead editor keys on catalog
    if opts.enabled("strip-editor-tags") {
        let vendor_keys: Vec<Vec<u8>> = cat
            .iter()
            .filter_map(|(k, _)| {
                if k.contains(&b':') || k.starts_with(b"msxpdf") {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        if !vendor_keys.is_empty() {
            for k in vendor_keys {
                cat.remove(&k);
            }
            report.apply(method("strip-editor-tags", "Strip editor DSI / XMP tags", 1));
        }
    }

    // write catalog back
    doc.objects.insert(cid, Object::Dictionary(cat));

    // ── page-level extras: thumbnails, annotations, page-level JS ──
    strip_page_extras(doc, report, opts);
}

fn has_widget_annotations(doc: &Document) -> bool {
    let pages = super::collect_page_ids(doc);
    for pid in pages {
        if let Some(Object::Array(arr)) = doc
            .objects
            .get(&pid)
            .and_then(|o| o.as_dict().ok())
            .and_then(|d| d.get(b"Annots").ok())
        {
            for a in arr {
                if let Object::Reference(aid) = a {
                    if annot_subtype(doc, *aid).as_slice() == b"Widget" {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// True for annotation subtypes that visually paint on the page (stamps,
/// handwritten ink signatures, free text, highlights, shapes).
fn is_visual_markup_annot(subtype: &[u8]) -> bool {
    matches!(
        subtype,
        b"FreeText"
            | b"Stamp"
            | b"Ink"
            | b"Highlight"
            | b"Underline"
            | b"StrikeOut"
            | b"Squiggly"
            | b"Line"
            | b"Square"
            | b"Circle"
            | b"Polygon"
            | b"PolyLine"
    )
}

fn strip_page_extras(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    let pages = super::collect_page_ids(doc);
    for pid in pages {
        // /Thumb thumbnails
        if opts.enabled("strip-thumbnails") {
            let thumb_ref: Option<ObjectId> = match doc
                .objects
                .get(&pid)
                .and_then(|o| o.as_dict().ok())
                .and_then(|d| d.get(b"Thumb").ok())
            {
                Some(Object::Reference(id)) => Some(*id),
                _ => None,
            };
            let mut removed = false;
            if let Some(tid) = thumb_ref {
                if doc.objects.remove(&tid).is_some() {
                    removed = true;
                }
            }
            with_page_dict(doc, pid, |d| {
                if d.remove(b"Thumb").is_some() {
                    removed = true;
                }
            });
            if removed {
                report.apply(method("strip-thumbnails", "Strip page /Thumb references", 1));
            }
        }

        // page-level /AA (additional actions, e.g. JavaScript)
        if opts.enabled("strip-javascript") {
            let mut removed = false;
            with_page_dict(doc, pid, |d| {
                if d.remove(b"AA").is_some() {
                    removed = true;
                }
            });
            if removed {
                report.apply(method("strip-javascript", "Strip embedded JavaScript", 1));
            }
        }

        // /Annots
        let annots: Vec<Object> = match doc
            .objects
            .get(&pid)
            .and_then(|o| o.as_dict().ok())
            .and_then(|d| d.get(b"Annots").ok())
        {
            Some(Object::Array(arr)) => arr.clone(),
            _ => continue,
        };
        if annots.is_empty() {
            continue;
        }

        let mut kept: Vec<Object> = Vec::new();
        let mut drop_ids: Vec<ObjectId> = Vec::new();
        let mut list_changed = false;
        let mut dropped_annots = 0u32;
        let mut dropped_3d = 0u32;
        let mut stripped_js = 0u32;

        for a in annots {
            let aid = match &a {
                Object::Reference(id) => Some(*id),
                _ => None,
            };
            let subtype = aid.map(|id| annot_subtype(doc, id)).unwrap_or_default();
            let is_link = subtype.as_slice() == b"Link";
            let is_widget = subtype.as_slice() == b"Widget";
            let is_3d = subtype.as_slice() == b"3D";

            if is_3d && opts.enabled("strip-3d") {
                list_changed = true;
                dropped_3d += 1;
                if let Some(id) = aid {
                    drop_ids.push(id);
                }
                continue;
            }
            let has_ap = aid
                .and_then(|id| doc.objects.get(&id))
                .and_then(|o| o.as_dict().ok())
                .and_then(|d| d.get(b"AP").ok())
                .is_some();
            let explicit_strip_annots = opts
                .overrides
                .get("strip-annotations")
                .copied()
                .unwrap_or(false);
            let keep_visual_markup =
                !explicit_strip_annots && is_visual_markup_annot(&subtype) && has_ap;
            if !is_link && !is_widget && !keep_visual_markup && opts.enabled("strip-annotations") {
                list_changed = true;
                dropped_annots += 1;
                if let Some(id) = aid {
                    drop_ids.push(id);
                }
                continue;
            }
            // kept annotation: strip embedded JavaScript actions from it
            if opts.enabled("strip-javascript") {
                if let Some(id) = aid {
                    // Check /A for a JavaScript action (borrow doc immutably
                    // while the annotation dict is only borrowed later).
                    let action = doc
                        .objects
                        .get(&id)
                        .and_then(|o| o.as_dict().ok())
                        .and_then(|d| d.get(b"A").ok())
                        .cloned();
                    if action.as_ref().map(|a| is_js_action(doc, a)).unwrap_or(false) {
                        if let Some(obj) = doc.objects.get_mut(&id) {
                            if let Ok(d) = obj.as_dict_mut() {
                                d.remove(b"A");
                            }
                        }
                        stripped_js += 1;
                    }
                    if let Some(obj) = doc.objects.get_mut(&id) {
                        if let Ok(d) = obj.as_dict_mut() {
                            if d.remove(b"AA").is_some() {
                                stripped_js += 1;
                            }
                        }
                    }
                }
            }
            kept.push(a);
        }

        if list_changed {
            if kept.is_empty() {
                with_page_dict(doc, pid, |d| {
                    d.remove(b"Annots");
                });
            } else {
                with_page_dict(doc, pid, |d| {
                    d.set("Annots", Object::Array(kept));
                });
            }
            for did in drop_ids {
                doc.objects.remove(&did);
            }
            if dropped_annots > 0 {
                report.apply(method(
                    "strip-annotations",
                    "Strip non-link annotations",
                    1,
                ));
            }
            if dropped_3d > 0 {
                report.apply(method("strip-3d", "Strip 3D data", 1));
            }
        }
        if stripped_js > 0 {
            report.apply(method("strip-javascript", "Strip embedded JavaScript", 1));
        }
    }
}

fn annot_subtype(doc: &Document, aid: ObjectId) -> Vec<u8> {
    match doc
        .objects
        .get(&aid)
        .and_then(|o| o.as_dict().ok())
        .and_then(|d| d.get(b"Subtype").ok())
    {
        Some(Object::Name(n)) => n.clone(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Stage 3 · Per-page resource cleanup
// ---------------------------------------------------------------------------

const RES_CATEGORIES: &[(&[u8], &str, &str)] = &[
    (b"Font", "cleanup-unused-fonts", "Remove unused font resources"),
    (b"XObject", "cleanup-unused-xobjects", "Remove unused XObject resources"),
    (b"ColorSpace", "cleanup-unused-colorspaces", "Remove unused color spaces"),
    (b"Pattern", "cleanup-unused-patterns", "Remove unused patterns"),
    (b"Shading", "cleanup-unused-shadings", "Remove unused shadings"),
    (b"ExtGState", "cleanup-unused-extgstates", "Remove unused ExtGState"),
    (b"Properties", "cleanup-unused-properties", "Remove unused properties"),
];

pub fn cleanup_page_resources(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    let pages = super::collect_page_ids(doc);
    // usage sets for resource dictionaries that are shared by reference
    let mut ref_usage: HashMap<ObjectId, HashSet<String>> = HashMap::new();
    // usage sets for resource dictionaries that live inline on a page
    let mut inline_usage: HashMap<ObjectId, HashSet<String>> = HashMap::new();

    for pid in &pages {
        // Resolve /Resources, walking up the page tree for inherited resources.
        let mut cur = Some(*pid);
        let mut found_ref: Option<ObjectId> = None;
        let mut found_inline: Option<Dictionary> = None;
        let mut owned_inline = false;
        let mut depth = 0u32;
        while let Some(cid) = cur {
            if depth > 32 {
                break;
            }
            depth += 1;
            let Some(dict) = doc.objects.get(&cid).and_then(|o| o.as_dict().ok()) else {
                break;
            };
            match dict.get(b"Resources") {
                Ok(Object::Reference(rid)) => {
                    found_ref = Some(*rid);
                    break;
                }
                Ok(Object::Dictionary(rd)) => {
                    found_inline = Some(rd.clone());
                    owned_inline = cid == *pid;
                    break;
                }
                _ => {}
            }
            cur = match dict.get(b"Parent") {
                Ok(Object::Reference(p)) => Some(*p),
                _ => None,
            };
        }

        let res_dict: Option<Dictionary> = match &found_ref {
            Some(rid) => doc
                .objects
                .get(rid)
                .and_then(|o| o.as_dict().ok())
                .cloned(),
            None => found_inline.clone(),
        };

        let mut used = HashSet::new();
        gather_page_names(doc, *pid, res_dict.as_ref(), &mut used);

        if let Some(rid) = found_ref {
            ref_usage.entry(rid).or_default().extend(used);
        } else if owned_inline {
            // Inherited inline resources may be shared — leave those alone.
            inline_usage.insert(*pid, used);
        }
    }

    let mut dropped: HashMap<&'static str, u32> = HashMap::new();

    // Clean referenced resource dictionaries (once each, with the union of names).
    let mut ref_ids: Vec<ObjectId> = ref_usage.keys().copied().collect();
    ref_ids.sort();
    for rid in ref_ids {
        let Some(used) = ref_usage.get(&rid) else {
            continue;
        };
        let Some(mut res) = doc
            .objects
            .get(&rid)
            .and_then(|o| o.as_dict().ok())
            .cloned()
        else {
            continue;
        };
        if clean_resources(&mut res, used, opts, &mut dropped) {
            if let Some(obj) = doc.objects.get_mut(&rid) {
                if let Ok(d) = obj.as_dict_mut() {
                    *d = res;
                }
            }
        }
    }

    // Clean inline resource dictionaries that live directly on a page.
    let mut inline_ids: Vec<ObjectId> = inline_usage.keys().copied().collect();
    inline_ids.sort();
    for pid in inline_ids {
        let Some(used) = inline_usage.get(&pid) else {
            continue;
        };
        let Some(mut res) = doc
            .objects
            .get(&pid)
            .and_then(|o| o.as_dict().ok())
            .and_then(|d| match d.get(b"Resources") {
                Ok(Object::Dictionary(rd)) => Some(rd.clone()),
                _ => None,
            })
        else {
            continue;
        };
        if clean_resources(&mut res, used, opts, &mut dropped) {
            with_page_dict(doc, pid, |d| {
                d.set("Resources", Object::Dictionary(res));
            });
        }
    }

    // Report the categories that actually dropped something.
    for (_, id, name) in RES_CATEGORIES {
        if dropped.get(id).copied().unwrap_or(0) > 0 {
            report.apply(method(id, name, 3));
        }
    }
}

/// Drop entries of `res` whose key is not in `used`. Returns true if changed.
fn clean_resources(
    res: &mut Dictionary,
    used: &HashSet<String>,
    opts: &CompressOptions,
    dropped: &mut HashMap<&'static str, u32>,
) -> bool {
    let mut changed = false;
    for (key, id, _name) in RES_CATEGORIES {
        if !opts.enabled(id) {
            continue;
        }
        let to_remove: Vec<Vec<u8>> = match res.get(key) {
            Ok(Object::Dictionary(entries)) => entries
                .iter()
                .filter(|(name, _)| !used.contains(String::from_utf8_lossy(name).as_ref()))
                .map(|(name, _)| name.clone())
                .collect(),
            _ => continue,
        };
        if !to_remove.is_empty() {
            if let Ok(Object::Dictionary(entries)) = res.get_mut(key) {
                for name in &to_remove {
                    entries.remove(name);
                }
                *dropped.entry(id).or_insert(0) += to_remove.len() as u32;
                changed = true;
            }
        }
        // Drop empty sub-dictionaries left behind when enabled.
        if opts.enabled("cleanup-empty-resources") {
            let is_empty = matches!(res.get(key), Ok(Object::Dictionary(d)) if d.is_empty());
            if is_empty {
                res.remove(key);
                changed = true;
            }
        }
    }
    changed
}

fn page_content_bytes(doc: &Document, page_id: ObjectId) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(dict) = doc.objects.get(&page_id).and_then(|o| o.as_dict().ok()) else {
        return out;
    };
    match dict.get(b"Contents") {
        Ok(Object::Reference(id)) => push_stream_plain(doc, *id, &mut out),
        Ok(Object::Array(arr)) => {
            for item in arr {
                if let Object::Reference(id) = item {
                    push_stream_plain(doc, *id, &mut out);
                    out.push(b'\n');
                }
            }
        }
        _ => {}
    }
    out
}

fn push_stream_plain(doc: &Document, id: ObjectId, out: &mut Vec<u8>) {
    if let Some(Object::Stream(s)) = doc.objects.get(&id) {
        match s.get_plain_content() {
            Ok(data) => out.extend_from_slice(&data),
            Err(_) => out.extend_from_slice(&s.content),
        }
    }
}

fn gather_page_names(
    doc: &Document,
    page_id: ObjectId,
    res: Option<&Dictionary>,
    used: &mut HashSet<String>,
) {
    scan_names(&page_content_bytes(doc, page_id), used);

    // annotation appearance streams
    if let Some(dict) = doc.objects.get(&page_id).and_then(|o| o.as_dict().ok()) {
        if let Ok(Object::Array(arr)) = dict.get(b"Annots") {
            for a in arr {
                if let Object::Reference(aid) = a {
                    scan_annot_appearance(doc, *aid, used, 0);
                }
            }
        }
    }

    // Form XObjects reachable from the resource dictionary
    if let Some(r) = res {
        scan_forms(doc, r, used, 0);
    }
}

fn scan_annot_appearance(doc: &Document, annot_id: ObjectId, used: &mut HashSet<String>, depth: u32) {
    if depth > 2 {
        return;
    }
    let Some(d) = doc.objects.get(&annot_id).and_then(|o| o.as_dict().ok()) else {
        return;
    };
    let Some(ap_obj) = d.get(b"AP").ok().cloned() else {
        return;
    };
    let Some(ap) = resolve_dict(doc, &ap_obj) else {
        return;
    };
    // Scan /N, /R, /D appearance states so rollover/down states stay valid.
    for key in [b"N".as_slice(), b"R".as_slice(), b"D".as_slice()] {
        match ap.get(key) {
            Ok(Object::Reference(id)) => {
                if let Some(Object::Stream(s)) = doc.objects.get(id) {
                    if let Ok(data) = s.get_plain_content() {
                        scan_names(&data, used);
                    }
                    if let Ok(res_obj) = s.dict.get(b"Resources") {
                        if let Some(sub) = resolve_dict(doc, res_obj) {
                            scan_forms(doc, &sub, used, depth + 1);
                        }
                    }
                }
            }
            Ok(Object::Dictionary(states)) => {
                for (_, v) in states.iter() {
                    if let Object::Reference(id) = v {
                        if let Some(Object::Stream(s)) = doc.objects.get(id) {
                            if let Ok(data) = s.get_plain_content() {
                                scan_names(&data, used);
                            }
                            if let Ok(res_obj) = s.dict.get(b"Resources") {
                                if let Some(sub) = resolve_dict(doc, res_obj) {
                                    scan_forms(doc, &sub, used, depth + 1);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn scan_forms(doc: &Document, res: &Dictionary, used: &mut HashSet<String>, depth: u32) {
    if depth > 6 {
        return;
    }
    // Tiling pattern streams can reference fonts/XObjects.
    if let Ok(Object::Dictionary(patterns)) = res.get(b"Pattern") {
        for (_, v) in patterns.iter() {
            let Object::Reference(pid) = v else { continue };
            if let Some(Object::Stream(s)) = doc.objects.get(pid) {
                if let Ok(data) = s.get_plain_content() {
                    scan_names(&data, used);
                }
                if let Ok(res_obj) = s.dict.get(b"Resources") {
                    if let Some(sub) = resolve_dict(doc, res_obj) {
                        scan_forms(doc, &sub, used, depth + 1);
                    }
                }
            }
        }
    }
    let Ok(Object::Dictionary(xobjs)) = res.get(b"XObject") else {
        return;
    };
    for (_, v) in xobjs.iter() {
        let Object::Reference(sid) = v else { continue };
        let Some(Object::Stream(s)) = doc.objects.get(sid) else {
            continue;
        };
        let is_form = matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Form");
        if !is_form {
            continue;
        }
        if let Ok(data) = s.get_plain_content() {
            scan_names(&data, used);
        }
        if let Ok(res_obj) = s.dict.get(b"Resources") {
            if let Some(sub) = resolve_dict(doc, res_obj) {
                scan_forms(doc, &sub, used, depth + 1);
            }
        }
    }
}

/// Decode PDF `#XX` hex escapes in a name token so `/F#201` matches dict key `F 1`.
fn decode_pdf_name(raw: &[u8]) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'#' && i + 2 < raw.len() {
            let hi = (raw[i + 1] as char).to_digit(16);
            let lo = (raw[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Collect every `/Name` token in a content stream.
fn scan_names(content: &[u8], used: &mut HashSet<String>) {
    let mut i = 0usize;
    while i < content.len() {
        match content[i] {
            b'/' => {
                i += 1;
                let start = i;
                while i < content.len() && is_name_char(content[i]) {
                    i += 1;
                }
                if i > start {
                    let raw = &content[start..i];
                    used.insert(String::from_utf8_lossy(raw).to_string());
                    if raw.contains(&b'#') {
                        used.insert(decode_pdf_name(raw));
                    }
                }
            }
            b'%' => {
                while i < content.len() && content[i] != b'\n' && content[i] != b'\r' {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

fn is_name_char(c: u8) -> bool {
    !c.is_ascii_whitespace() && !b"()<>[]{}/%".contains(&c)
}

// ---------------------------------------------------------------------------
// Stage 4 · Object sweep — remove unreachable objects
// ---------------------------------------------------------------------------

pub fn sweep_unreferenced(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    if !opts.enabled("sweep-unreferenced") {
        return;
    }
    let mut roots: Vec<ObjectId> = Vec::new();
    for key in [b"Root".as_slice(), b"Info".as_slice()] {
        if let Ok(Object::Reference(id)) = doc.trailer.get(key) {
            roots.push(*id);
        }
    }
    let mut reachable: HashSet<ObjectId> = HashSet::new();
    let mut queue = roots;
    while let Some(id) = queue.pop() {
        if !reachable.insert(id) {
            continue;
        }
        let Some(obj) = doc.objects.get(&id) else {
            continue;
        };
        collect_refs_into(obj, &mut queue);
    }
    let before = doc.objects.len();
    doc.objects.retain(|id, _| reachable.contains(id));
    let removed = before - doc.objects.len();
    if removed > 0 {
        report.apply(method("sweep-unreferenced", "Remove unreachable objects", 4));
    }
}

fn collect_refs_into(obj: &Object, out: &mut Vec<ObjectId>) {
    collect_refs_depth(obj, out, 0);
}

fn collect_refs_depth(obj: &Object, out: &mut Vec<ObjectId>, depth: u32) {
    if depth > 64 {
        return;
    }
    match obj {
        Object::Reference(id) => out.push(*id),
        Object::Array(arr) => {
            for v in arr {
                collect_refs_depth(v, out, depth + 1);
            }
        }
        Object::Dictionary(d) => {
            for (_, v) in d.iter() {
                collect_refs_depth(v, out, depth + 1);
            }
        }
        Object::Stream(s) => {
            for (_, v) in s.dict.iter() {
                collect_refs_depth(v, out, depth + 1);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Stage 5 · Deduplication
// ---------------------------------------------------------------------------

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

pub fn dedup_streams(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    if !opts.enabled("dedup-streams") {
        return;
    }
    let mut groups: HashMap<u64, Vec<ObjectId>> = HashMap::new();
    let mut ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    ids.sort();
    for id in ids {
        if let Some(Object::Stream(s)) = doc.objects.get(&id) {
            groups.entry(fnv1a(&s.content)).or_default().push(id);
        }
    }
    if groups.values().all(|g| g.len() < 2) {
        return;
    }

    let mut remap: HashMap<ObjectId, ObjectId> = HashMap::new();
    for ids in groups.values() {
        if ids.len() < 2 {
            continue;
        }
        let first = ids[0];
        let Some(Object::Stream(first_s)) = doc.objects.get(&first) else {
            continue;
        };
        let first_dict = first_s.dict.clone();
        let first_content = first_s.content.clone();
        for &dup in &ids[1..] {
            let same = match doc.objects.get(&dup) {
                Some(Object::Stream(s)) => s.content == first_content && s.dict == first_dict,
                _ => false,
            };
            if same {
                remap.insert(dup, first);
            }
        }
    }
    if remap.is_empty() {
        return;
    }

    let mut dedup_content = false;
    let mut dedup_font = false;
    let mut dedup_xobj = false;
    for (&dup, _) in &remap {
        if let Some(Object::Stream(s)) = doc.objects.get(&dup) {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Image" || n.as_slice() == b"Form")
            {
                dedup_xobj = true;
            } else if s.dict.get(b"Length1").is_ok() || s.dict.get(b"Length2").is_ok() {
                dedup_font = true;
            } else {
                dedup_content = true;
            }
        }
    }

    // Rewrite every reference to a duplicate so it points at the first copy.
    replace_in_dict(&mut doc.trailer, &remap);
    for (_, obj) in doc.objects.iter_mut() {
        replace_in_obj(obj, &remap);
    }
    doc.objects.retain(|id, _| !remap.contains_key(id));
    report.apply(method("dedup-streams", "Deduplicate identical streams", 5));
    if dedup_content {
        report.apply(method(
            "dedup-content-streams",
            "Deduplicate content streams",
            5,
        ));
    }
    if dedup_font {
        report.apply(method("dedup-font-programs", "Deduplicate font programs", 5));
    }
    if dedup_xobj {
        report.apply(method("dedup-xobjects", "Deduplicate XObjects", 5));
    }
}

fn replace_in_dict(dict: &mut Dictionary, remap: &HashMap<ObjectId, ObjectId>) {
    for (_, v) in dict.iter_mut() {
        replace_in_obj(v, remap);
    }
}

fn replace_in_obj(obj: &mut Object, remap: &HashMap<ObjectId, ObjectId>) {
    match obj {
        Object::Reference(id) => {
            if let Some(&to) = remap.get(id) {
                *id = to;
            }
        }
        Object::Array(arr) => {
            for v in arr.iter_mut() {
                replace_in_obj(v, remap);
            }
        }
        Object::Dictionary(d) => replace_in_dict(d, remap),
        Object::Stream(s) => replace_in_dict(&mut s.dict, remap),
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Stage 6 · Stream recompression
// ---------------------------------------------------------------------------

pub fn recompress_streams(doc: &mut Document, report: &mut Report, opts: &CompressOptions) {
    if !opts.enabled("recompress-flate")
        && !opts.enabled("recompress-content-streams")
        && !opts.enabled("normalize-stream-filters")
    {
        return;
    }
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    let mut ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    ids.sort();
    let mut changed_flate = 0u32;
    let mut changed_raw = 0u32;

    for id in ids {
        // Classify the stream: 1 = already Flate or LZW, 0 = unfiltered, -1 = skip
        let kind: i8 = match doc.objects.get(&id) {
            Some(Object::Stream(s)) => {
                let is_image = matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n.as_slice() == b"Image");
                if is_image {
                    -1
                } else if is_plain_flate(s) || is_plain_lzw(s) {
                    1
                } else if s.dict.get(b"Filter").is_err() {
                    0
                } else {
                    -1
                }
            }
            _ => -1,
        };
        if kind < 0 {
            continue;
        }

        let plain: Vec<u8> = match doc.objects.get(&id) {
            Some(Object::Stream(s)) => {
                if kind == 1 {
                    match s.get_plain_content() {
                        Ok(p) => p,
                        Err(_) => continue,
                    }
                } else {
                    s.content.clone()
                }
            }
            _ => continue,
        };
        if plain.is_empty() {
            continue;
        }
        let cur_len = match doc.objects.get(&id) {
            Some(Object::Stream(s)) => s.content.len(),
            _ => continue,
        };

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        if enc.write_all(&plain).is_err() {
            continue;
        }
        let Ok(out) = enc.finish() else {
            continue;
        };

        if out.len() < cur_len {
            if let Some(Object::Stream(s)) = doc.objects.get_mut(&id) {
                s.dict.remove(b"DecodeParms");
                s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                s.set_content(out);
            }
            if kind == 1 {
                changed_flate += 1;
            } else {
                changed_raw += 1;
            }
        }
    }

    if changed_flate > 0 {
        report.apply(method("recompress-flate", "Recompress Flate streams", 6));
    }
    if changed_raw > 0 {
        report.apply(method(
            "recompress-content-streams",
            "Recompress content streams",
            6,
        ));
    }
}

/// Replace embedded `/ICCBased` color space arrays (N=1/3/4) with their
/// standard device equivalents (`/DeviceGray`, `/DeviceRGB`, `/DeviceCMYK`)
/// so bulky 50–500 KB ICC profiles can be swept out.
pub fn strip_icc_profiles(doc: &mut Document, report: &mut Report) -> u32 {
    let mut profile_channels: HashMap<ObjectId, i64> = HashMap::new();
    for (&id, obj) in &doc.objects {
        if let Object::Stream(s) = obj {
            if let Ok(Object::Integer(n)) = s.dict.get(b"N") {
                if matches!(*n, 1 | 3 | 4) && s.content.len() >= 128 {
                    profile_channels.insert(id, *n);
                }
            }
        }
    }
    if profile_channels.is_empty() {
        return 0;
    }

    let mut replaced = 0u32;
    fn replace_icc(obj: &mut Object, profiles: &HashMap<ObjectId, i64>, replaced: &mut u32) {
        match obj {
            Object::Array(arr) => {
                if arr.len() == 2
                    && matches!(arr.first(), Some(Object::Name(n)) if n.as_slice() == b"ICCBased")
                {
                    if let Some(Object::Reference(pid)) = arr.get(1) {
                        if let Some(&n) = profiles.get(pid) {
                            let dev = match n {
                                1 => b"DeviceGray".as_slice(),
                                3 => b"DeviceRGB".as_slice(),
                                4 => b"DeviceCMYK".as_slice(),
                                _ => return,
                            };
                            *obj = Object::Name(dev.to_vec());
                            *replaced += 1;
                            return;
                        }
                    }
                }
                for item in arr.iter_mut() {
                    replace_icc(item, profiles, replaced);
                }
            }
            Object::Dictionary(d) => {
                for (_, v) in d.iter_mut() {
                    replace_icc(v, profiles, replaced);
                }
            }
            Object::Stream(s) => {
                for (_, v) in s.dict.iter_mut() {
                    replace_icc(v, profiles, replaced);
                }
            }
            _ => {}
        }
    }

    for obj in doc.objects.values_mut() {
        replace_icc(obj, &profile_channels, &mut replaced);
    }
    if replaced > 0 {
        report.apply(method(
            "cleanup-unused-colorspaces",
            "Replace bulky ICC color profiles",
            3,
        ));
    }
    replaced
}

/// True when the stream's filter chain is exactly `[LZWDecode]`.
fn is_plain_lzw(s: &Stream) -> bool {
    let filters: Vec<&[u8]> = match s.dict.get(b"Filter") {
        Ok(Object::Name(n)) => vec![n.as_slice()],
        Ok(Object::Array(arr)) => arr
            .iter()
            .filter_map(|o| match o {
                Object::Name(n) => Some(n.as_slice()),
                _ => None,
            })
            .collect(),
        _ => return false,
    };
    filters.len() == 1 && filters[0] == b"LZWDecode"
}

/// True when the stream's filter chain is exactly `[FlateDecode]`.
fn is_plain_flate(s: &Stream) -> bool {
    let filters: Vec<&[u8]> = match s.dict.get(b"Filter") {
        Ok(Object::Name(n)) => vec![n.as_slice()],
        Ok(Object::Array(arr)) => arr
            .iter()
            .filter_map(|o| match o {
                Object::Name(n) => Some(n.as_slice()),
                _ => None,
            })
            .collect(),
        _ => return false,
    };
    filters.len() == 1 && filters[0] == b"FlateDecode"
}
