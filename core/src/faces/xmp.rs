//! XMP `mwg-rs:Regions` face tags embedded directly in JPEG files. This is a
//! *later* generation of the same data Picasa also wrote into `.picasa.ini`
//! `faces=` lines: Picasa's "store name tags in the photo" setting was on for
//! some libraries, and the rects sit in the same raw-JPEG space `faces=` does
//! (`AppliedToDimensions` is the stored JPEG size, not the oriented size), so
//! `faces::rotate_rect_raw_to_oriented` applies to these rects unchanged,
//! same as the ini import.
//!
//! [`extract_xmp_packet`] walks JPEG segments for the XMP APP1 payload;
//! [`parse_regions`] reads `mwg-rs:Regions` out of that payload;
//! [`regions_from_jpeg`] does both. ExtendedXMP
//! (`http://ns.adobe.com/xmp/extension/`, used when a packet would not fit in
//! one APP1 segment) is not handled -- a corpus check didn't need it and left
//! it unchecked, so a region split across an extension packet is silently
//! missed here.

use std::collections::HashMap;

use quick_xml::events::{BytesStart, Event};
use quick_xml::name::QName;
use quick_xml::Reader;

/// One face region read out of a file's embedded XMP: `rect` is `[l, t, r,
/// b]`, normalised, in the same raw-JPEG space as `sidecar::FaceTag::rect`
/// *before* rotation -- the caller still owes it a
/// `faces::rotate_rect_raw_to_oriented` call against the file's EXIF
/// orientation.
#[derive(Debug, Clone, PartialEq)]
pub struct XmpRegion {
    pub name: String,
    pub rect: [f32; 4],
}

const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

/// Outcome of walking a byte buffer for the XMP APP1 segment.
#[derive(Debug, PartialEq)]
pub enum XmpScan<'a> {
    Found(&'a [u8]),
    /// The walk reached SOS, EOI, or a marker it couldn't make sense of
    /// without ever seeing an XMP APP1: this buffer has none, whether or
    /// not it's a full file.
    NotFound,
    /// The buffer ran out before a segment's declared length could be read
    /// in full -- expected when `bytes` is a truncated prefix rather than
    /// the whole file. A caller reading a prefix should read more and
    /// retry; a caller already holding the whole file should treat this the
    /// same as `NotFound`.
    Truncated,
}

/// Walks JPEG segments from SOI looking for the XMP APP1 packet: every APP1
/// (0xFFE1) segment whose payload starts with the Adobe XMP header holds the
/// region data; any other APP1 (EXIF's own, ExtendedXMP, ICC profiles never
/// use APP1) is skipped. Stops at SOS (0xFFDA), where entropy-coded scan
/// data begins and no more markers can be parsed, or at EOI.
pub fn scan_xmp_packet(bytes: &[u8]) -> XmpScan<'_> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return XmpScan::NotFound; // not a JPEG
    }
    let mut pos = 2usize;
    loop {
        if pos >= bytes.len() {
            return XmpScan::Truncated;
        }
        if bytes[pos] != 0xFF {
            return XmpScan::NotFound; // not a marker where one is expected
        }
        // The JPEG spec allows any number of 0xFF fill bytes before a marker.
        let mut marker_pos = pos + 1;
        while marker_pos < bytes.len() && bytes[marker_pos] == 0xFF {
            marker_pos += 1;
        }
        if marker_pos >= bytes.len() {
            return XmpScan::Truncated;
        }
        let marker = bytes[marker_pos];
        pos = marker_pos + 1;

        if marker == 0xD9 {
            return XmpScan::NotFound; // EOI
        }
        if marker == 0xDA {
            return XmpScan::NotFound; // SOS: entropy data follows, stop
        }
        if (0xD0..=0xD7).contains(&marker) {
            continue; // RST markers carry no length
        }
        if pos + 2 > bytes.len() {
            return XmpScan::Truncated;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 {
            return XmpScan::NotFound; // malformed length: give up cleanly
        }
        let payload_start = pos + 2;
        let payload_end = match payload_start.checked_add(seg_len - 2) {
            Some(end) => end,
            None => return XmpScan::NotFound,
        };
        if payload_end > bytes.len() {
            return XmpScan::Truncated;
        }
        let payload = &bytes[payload_start..payload_end];

        if marker == 0xE1 && payload.starts_with(XMP_HEADER) {
            return XmpScan::Found(&payload[XMP_HEADER.len()..]);
        }

        pos = payload_end;
    }
}

/// Extracts the XMP packet from a JPEG's APP1 segment, if any. `None` for a
/// non-JPEG input or a JPEG with no XMP APP1. A caller that only has a prefix
/// of the file and needs to tell "no XMP" from "read more and retry" uses
/// [`scan_xmp_packet`] directly instead.
pub fn extract_xmp_packet(bytes: &[u8]) -> Option<&[u8]> {
    match scan_xmp_packet(bytes) {
        XmpScan::Found(packet) => Some(packet),
        XmpScan::NotFound | XmpScan::Truncated => None,
    }
}

/// XMP `dc:subject` entries: Picasa's tags, written as
/// `<dc:subject><rdf:Bag><rdf:li>tag</rdf:li>...`. Trimmed, empties dropped,
/// case-insensitive duplicates removed, order kept.
pub fn parse_subjects(xmp: &[u8]) -> Vec<String> {
    let Some(root) = parse_tree(xmp) else { return Vec::new() };
    let Some(subject) = find_descendant(&root, "subject") else { return Vec::new() };
    let mut lis = Vec::new();
    find_all_descendants(subject, "li", &mut lis);
    let mut out: Vec<String> = Vec::new();
    for li in lis {
        let t = li.text.trim();
        if !t.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_owned());
        }
    }
    out
}

/// `parse_subjects` over a JPEG's XMP packet; empty without one.
pub fn subjects_from_jpeg(bytes: &[u8]) -> Vec<String> {
    extract_xmp_packet(bytes).map(parse_subjects).unwrap_or_default()
}

// ── A minimal XML tree, just enough to read Regions out of ────────────────

/// One element, with its attributes and children in document order. Text
/// content is collected in reading order without regard to intervening
/// child elements -- fine for the leaf text this module reads (a region's
/// `stArea:x` and friends never mix text with child elements).
struct XmlNode {
    local_name: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
    text: String,
}

fn local_name_of(name: QName) -> String {
    String::from_utf8_lossy(name.local_name().as_ref()).into_owned()
}

fn collect_attrs(start: &BytesStart) -> Vec<(String, String)> {
    start
        .attributes()
        .filter_map(Result::ok)
        .filter_map(|a| {
            let key = local_name_of(a.key);
            let value = a.unescape_value().ok()?.into_owned();
            Some((key, value))
        })
        .collect()
}

/// Parses `xmp` into a tree rooted at the document's single top-level
/// element (`x:xmpmeta`). `None` on malformed XML or an empty document --
/// callers treat that the same as "no regions found".
fn parse_tree(xmp: &[u8]) -> Option<XmlNode> {
    let mut reader = Reader::from_reader(xmp);
    reader.config_mut().trim_text(true);

    // Sentinel root so the top-level element has somewhere to attach; popped
    // off at the end.
    let mut stack: Vec<XmlNode> =
        vec![XmlNode { local_name: String::new(), attrs: Vec::new(), children: Vec::new(), text: String::new() }];

    loop {
        match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) => {
                stack.push(XmlNode {
                    local_name: local_name_of(e.name()),
                    attrs: collect_attrs(&e),
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            Ok(Event::Empty(e)) => {
                let node = XmlNode {
                    local_name: local_name_of(e.name()),
                    attrs: collect_attrs(&e),
                    children: Vec::new(),
                    text: String::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                }
            }
            Ok(Event::End(_)) => {
                if stack.len() > 1 {
                    let done = stack.pop().unwrap();
                    stack.last_mut().unwrap().children.push(done);
                }
                // A stray end tag at the root is tolerated, not an error --
                // this reader only needs to find Regions, not validate XMP.
            }
            Ok(Event::Text(t)) => {
                if let (Ok(text), Some(node)) = (t.unescape(), stack.last_mut()) {
                    node.text.push_str(&text);
                }
            }
            Ok(_) => {} // comments, PIs, the XML declaration: irrelevant here
            Err(_) => return None, // malformed XML: nothing safe to salvage
        }
    }

    stack.pop().and_then(|root| root.children.into_iter().next())
}

fn find_descendant<'a>(node: &'a XmlNode, name: &str) -> Option<&'a XmlNode> {
    if node.local_name == name {
        return Some(node);
    }
    node.children.iter().find_map(|child| find_descendant(child, name))
}

fn find_all_descendants<'a>(node: &'a XmlNode, name: &str, out: &mut Vec<&'a XmlNode>) {
    if node.local_name == name {
        out.push(node);
    }
    for child in &node.children {
        find_all_descendants(child, name, out);
    }
}

/// Flattens every attribute and leaf-element text under `node` into one map
/// keyed by local name, first occurrence wins. This is what lets
/// [`parse_regions`] read both encodings found in the corpus with one code
/// path: `mwg-rs:Name="X"` as an attribute and `<mwg-rs:Name>X</
/// mwg-rs:Name>` as a child element both land under the key `"Name"`. Scoped
/// per call to a region's own `<rdf:li>` (or `AppliedToDimensions`) subtree,
/// so `x`/`y`/`w`/`h`/`unit` from `stArea:*` never collides with `w`/`h` from
/// `stDim:*` -- those live in different subtrees.
fn collect_fields(node: &XmlNode) -> HashMap<String, String> {
    let mut out = HashMap::new();
    collect_fields_into(node, &mut out);
    out
}

fn collect_fields_into(node: &XmlNode, out: &mut HashMap<String, String>) {
    for (k, v) in &node.attrs {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    for child in &node.children {
        if child.children.is_empty() {
            let text = child.text.trim();
            if !text.is_empty() {
                out.entry(child.local_name.clone()).or_insert_with(|| text.to_owned());
            }
        }
        collect_fields_into(child, out);
    }
}

/// Reads face regions out of an XMP packet (the payload
/// [`extract_xmp_packet`] returns): `mwg-rs:Regions` > `mwg-rs:RegionList` >
/// each `rdf:li`. Accepts both encodings found in a corpus check: attributes
/// on `rdf:Description` / `mwg-rs:Area` (`mwg-rs:Name`, `mwg-rs:Type`,
/// `stArea:x/y/w/h/unit`), and the same names as child elements. Matches on
/// local names only -- `QName::local_name` textually strips whatever prefix
/// is bound, so a packet using different prefixes for the `mwg-rs`/`stArea`
/// namespaces still parses.
///
/// A region is kept only when `Type` is absent or is `Face`
/// case-insensitively (Pet/Focus/BarCode are skipped); an empty or
/// whitespace-only name is skipped; `stArea:unit` must be `normalized`
/// (absent defaults to normalized, the MWG schema's own default) or `pixel`,
/// converted via `AppliedToDimensions`'s `stDim:w`/`stDim:h` when present --
/// a `pixel` region with no `AppliedToDimensions` is skipped, as is any
/// other unit. Centre+size converts to corners and clamps to [0, 1]; a
/// degenerate rect (`r <= l` or `b <= t`) after that is skipped.
pub fn parse_regions(xmp: &[u8]) -> Vec<XmpRegion> {
    let Some(root) = parse_tree(xmp) else { return Vec::new() };
    let Some(regions) = find_descendant(&root, "Regions") else { return Vec::new() };
    let Some(region_list) = find_descendant(regions, "RegionList") else { return Vec::new() };

    let applied_dims = find_descendant(regions, "AppliedToDimensions").and_then(|n| {
        let fields = collect_fields(n);
        let w: f32 = fields.get("w")?.parse().ok()?;
        let h: f32 = fields.get("h")?.parse().ok()?;
        (w > 0.0 && h > 0.0).then_some((w, h))
    });

    let mut li_nodes = Vec::new();
    find_all_descendants(region_list, "li", &mut li_nodes);

    li_nodes.into_iter().filter_map(|li| region_from_li(li, applied_dims)).collect()
}

fn region_from_li(li: &XmlNode, applied_dims: Option<(f32, f32)>) -> Option<XmpRegion> {
    let fields = collect_fields(li);

    if let Some(kind) = fields.get("Type") {
        if !kind.eq_ignore_ascii_case("face") {
            return None; // Pet, Focus, BarCode, etc.
        }
    }

    let name = fields.get("Name")?.trim().to_owned();
    if name.is_empty() {
        return None;
    }

    let x: f32 = fields.get("x")?.parse().ok()?;
    let y: f32 = fields.get("y")?.parse().ok()?;
    let w: f32 = fields.get("w")?.parse().ok()?;
    let h: f32 = fields.get("h")?.parse().ok()?;

    let unit = fields.get("unit").map(|u| u.to_ascii_lowercase());
    let (x, y, w, h) = match unit.as_deref() {
        None | Some("normalized") => (x, y, w, h),
        Some("pixel") => {
            let (aw, ah) = applied_dims?;
            (x / aw, y / ah, w / aw, h / ah)
        }
        Some(_) => return None, // an unrecognised unit can't be interpreted
    };

    let l = (x - w / 2.0).clamp(0.0, 1.0);
    let t = (y - h / 2.0).clamp(0.0, 1.0);
    let r = (x + w / 2.0).clamp(0.0, 1.0);
    let b = (y + h / 2.0).clamp(0.0, 1.0);
    if r <= l || b <= t {
        return None;
    }

    Some(XmpRegion { name, rect: [l, t, r, b] })
}

/// [`extract_xmp_packet`] then [`parse_regions`]; empty when either step
/// finds nothing.
pub fn regions_from_jpeg(bytes: &[u8]) -> Vec<XmpRegion> {
    match extract_xmp_packet(bytes) {
        Some(packet) => parse_regions(packet),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Picasa's dc:subject bag, as Picasa wrote it.
    #[test]
    fn parse_subjects_reads_a_dc_subject_bag() {
        let xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:subject><rdf:Bag><rdf:li>harnesstag</rdf:li><rdf:li>second tag</rdf:li><rdf:li> Harnesstag</rdf:li></rdf:Bag></dc:subject></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end="w"?>"#;
        assert_eq!(parse_subjects(xmp), vec!["harnesstag", "second tag"]);
        assert!(parse_subjects(b"<x/>").is_empty());
    }

    /// Builds a minimal JPEG byte vector: SOI, one APP1 per `app1_payloads`,
    /// then SOS and a stand-in for entropy-coded scan data (never parsed as
    /// markers).
    fn build_jpeg(app1_payloads: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8]; // SOI
        for payload in app1_payloads {
            out.push(0xFF);
            out.push(0xE1);
            let seg_len = (payload.len() + 2) as u16;
            out.extend_from_slice(&seg_len.to_be_bytes());
            out.extend_from_slice(payload);
        }
        out.push(0xFF);
        out.push(0xDA); // SOS
        out.extend_from_slice(b"\x00\x00not-real-scan-data");
        out
    }

    fn xmp_app1(xml: &str) -> Vec<u8> {
        let mut payload = XMP_HEADER.to_vec();
        payload.extend_from_slice(xml.as_bytes());
        payload
    }

    #[test]
    fn extract_finds_the_xmp_app1_and_skips_an_earlier_exif_app1() {
        let exif_payload = b"Exif\0\0not real exif data".to_vec();
        let xmp_payload = xmp_app1("<x:xmpmeta>hello</x:xmpmeta>");
        let jpeg = build_jpeg(&[&exif_payload, &xmp_payload]);

        let packet = extract_xmp_packet(&jpeg).expect("xmp packet should be found");
        assert_eq!(packet, b"<x:xmpmeta>hello</x:xmpmeta>");
    }

    #[test]
    fn extract_returns_none_for_non_jpeg_input() {
        assert!(extract_xmp_packet(b"not a jpeg at all").is_none());
    }

    #[test]
    fn extract_returns_none_when_no_app1_carries_the_xmp_header() {
        let exif_payload = b"Exif\0\0not real exif data".to_vec();
        let jpeg = build_jpeg(&[&exif_payload]);
        assert!(extract_xmp_packet(&jpeg).is_none());
    }

    #[test]
    fn scan_reports_truncated_for_a_short_prefix() {
        let xmp_payload = xmp_app1("<x:xmpmeta>hello</x:xmpmeta>");
        let jpeg = build_jpeg(&[&xmp_payload]);
        // Cut the buffer off mid-segment, well before SOS.
        let prefix = &jpeg[..jpeg.len() - 30];
        assert!(matches!(scan_xmp_packet(prefix), XmpScan::Truncated));
    }

    /// Wraps a `RegionList` body (the `<rdf:li>...</rdf:li>` entries) in the
    /// same `Regions`/`AppliedToDimensions` scaffold as a real sample, so
    /// each parsing test only has to write the li entries.
    fn regions_xml(applied_dims: &str, li_entries: &str) -> String {
        format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF>
  <rdf:Description>
   <mwg-rs:Regions rdf:parseType="Resource">
    {applied_dims}
    <mwg-rs:RegionList>
     <rdf:Bag>
      {li_entries}
     </rdf:Bag>
    </mwg-rs:RegionList>
   </mwg-rs:Regions>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#
        )
    }

    #[test]
    fn parse_regions_reads_the_attribute_form_and_skips_a_pet_region() {
        let li = r#"
      <rdf:li>
       <rdf:Description mwg-rs:Name="Family_Given" mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="0.77904" stArea:y="0.579703"
                     stArea:w="0.0618687" stArea:h="0.111427" stArea:unit="normalized"/>
       </rdf:Description>
      </rdf:li>
      <rdf:li>
       <rdf:Description mwg-rs:Name="Second_Person" mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="0.3" stArea:y="0.4" stArea:w="0.1" stArea:h="0.2" stArea:unit="normalized"/>
       </rdf:Description>
      </rdf:li>
      <rdf:li>
       <rdf:Description mwg-rs:Name="Fido" mwg-rs:Type="Pet">
        <mwg-rs:Area stArea:x="0.5" stArea:y="0.5" stArea:w="0.1" stArea:h="0.1" stArea:unit="normalized"/>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml(r#"<mwg-rs:AppliedToDimensions stDim:w="4752" stDim:h="3168" stDim:unit="pixel"/>"#, li);

        let regions = parse_regions(xml.as_bytes());
        let names: Vec<&str> = regions.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["Family_Given", "Second_Person"], "the Pet region must be skipped");
    }

    /// A real sample's numbers: centre+size to corners, checked against known
    /// values (within 1e-3).
    #[test]
    fn parse_regions_matches_a_known_sample_conversion() {
        let li = r#"
      <rdf:li>
       <rdf:Description mwg-rs:Name="Family_Given" mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="0.77904" stArea:y="0.579703"
                     stArea:w="0.0618687" stArea:h="0.111427" stArea:unit="normalized"/>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml("", li);

        let regions = parse_regions(xml.as_bytes());
        assert_eq!(regions.len(), 1);
        let [l, t, r, b] = regions[0].rect;
        assert!((l - 0.7481).abs() < 1e-3, "l={l}");
        assert!((t - 0.5240).abs() < 1e-3, "t={t}");
        assert!((r - 0.8100).abs() < 1e-3, "r={r}");
        assert!((b - 0.6354).abs() < 1e-3, "b={b}");
    }

    #[test]
    fn parse_regions_reads_the_child_element_form() {
        let li = r#"
      <rdf:li>
       <rdf:Description>
        <mwg-rs:Name>Element_Person</mwg-rs:Name>
        <mwg-rs:Type>Face</mwg-rs:Type>
        <mwg-rs:Area>
         <rdf:Description>
          <stArea:x>0.3</stArea:x>
          <stArea:y>0.4</stArea:y>
          <stArea:w>0.1</stArea:w>
          <stArea:h>0.2</stArea:h>
          <stArea:unit>normalized</stArea:unit>
         </rdf:Description>
        </mwg-rs:Area>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml("", li);

        let regions = parse_regions(xml.as_bytes());
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].name, "Element_Person");
        let [l, t, r, b] = regions[0].rect;
        assert!((l - 0.25).abs() < 1e-6, "l={l}");
        assert!((t - 0.30).abs() < 1e-6, "t={t}");
        assert!((r - 0.35).abs() < 1e-6, "r={r}");
        assert!((b - 0.50).abs() < 1e-6, "b={b}");
    }

    #[test]
    fn parse_regions_converts_pixel_unit_via_applied_to_dimensions() {
        let li = r#"
      <rdf:li>
       <rdf:Description mwg-rs:Name="Pixel_Person" mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="500" stArea:y="1000" stArea:w="100" stArea:h="200" stArea:unit="pixel"/>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml(r#"<mwg-rs:AppliedToDimensions stDim:w="1000" stDim:h="2000" stDim:unit="pixel"/>"#, li);

        let regions = parse_regions(xml.as_bytes());
        assert_eq!(regions.len(), 1);
        let [l, t, r, b] = regions[0].rect;
        // centre (0.5, 0.5), size (0.1, 0.1) once normalised.
        assert!((l - 0.45).abs() < 1e-6, "l={l}");
        assert!((t - 0.45).abs() < 1e-6, "t={t}");
        assert!((r - 0.55).abs() < 1e-6, "r={r}");
        assert!((b - 0.55).abs() < 1e-6, "b={b}");
    }

    #[test]
    fn parse_regions_skips_a_pixel_region_with_no_applied_to_dimensions() {
        let li = r#"
      <rdf:li>
       <rdf:Description mwg-rs:Name="Pixel_Person" mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="500" stArea:y="1000" stArea:w="100" stArea:h="200" stArea:unit="pixel"/>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml("", li); // no AppliedToDimensions

        assert!(parse_regions(xml.as_bytes()).is_empty());
    }

    #[test]
    fn parse_regions_skips_an_empty_or_whitespace_name() {
        let li = r#"
      <rdf:li>
       <rdf:Description mwg-rs:Name="   " mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="0.3" stArea:y="0.4" stArea:w="0.1" stArea:h="0.2" stArea:unit="normalized"/>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml("", li);

        assert!(parse_regions(xml.as_bytes()).is_empty());
    }

    #[test]
    fn parse_regions_empty_xmp_is_empty() {
        assert!(parse_regions(b"<not-xmp/>").is_empty());
        assert!(parse_regions(b"").is_empty());
    }

    #[test]
    fn regions_from_jpeg_combines_both_steps() {
        let li = r#"
      <rdf:li>
       <rdf:Description mwg-rs:Name="Family_Given" mwg-rs:Type="Face">
        <mwg-rs:Area stArea:x="0.3" stArea:y="0.4" stArea:w="0.1" stArea:h="0.2" stArea:unit="normalized"/>
       </rdf:Description>
      </rdf:li>"#;
        let xml = regions_xml("", li);
        let jpeg = build_jpeg(&[&xmp_app1(&xml)]);

        let regions = regions_from_jpeg(&jpeg);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].name, "Family_Given");
    }

    #[test]
    fn regions_from_jpeg_empty_for_non_jpeg_input() {
        assert!(regions_from_jpeg(b"not a jpeg").is_empty());
    }
}
