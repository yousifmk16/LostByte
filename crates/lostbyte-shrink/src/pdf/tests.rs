//! PDF shrinker tests. PDFs are built in code with lopdf. Tests that need qpdf print
//! "skipped" when it is not on PATH.

use std::fs;
use std::path::{Path, PathBuf};

use lopdf::content::{Content, Operation};
use lopdf::encryption::{EncryptionState, EncryptionVersion, Permissions};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream, dictionary};

use super::*;
use crate::{Shrinker, Skip, temp_output_for};

/// How the test image is stored.
#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(not(feature = "jpeg"), allow(dead_code))]
enum Store {
    Raw,
    Flate,
    Jpeg(u8),
}

struct TestImage {
    w: u32,
    h: u32,
    gray: bool,
    store: Store,
    /// Drawn size on the page, in points.
    shown: (f64, f64),
}

/// Smooth gradients plus a little deterministic noise: compresses like a photo.
fn photo(w: u32, h: u32, comps: usize) -> Vec<u8> {
    let mut seed = 0x1234_5678u32;
    let mut px = Vec::with_capacity((w * h) as usize * comps);
    for y in 0..h {
        for x in 0..w {
            for c in 0..comps {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 28) as f32;
                let fx = x as f32 / w as f32;
                let fy = y as f32 / h as f32;
                let v = 128.0 + 90.0 * ((fx * 6.0 + c as f32).sin() * (fy * 4.0).cos()) + noise;
                px.push(v.clamp(0.0, 255.0) as u8);
            }
        }
    }
    px
}

#[cfg_attr(not(feature = "jpeg"), allow(dead_code))]
fn jpeg_bytes(px: &[u8], w: u32, h: u32, comps: usize, q: u8) -> Vec<u8> {
    super::codec::encode_jpeg(px, w as usize, h as usize, comps, q).unwrap()
}

fn image_stream(img: &TestImage) -> Stream {
    let comps = if img.gray { 1 } else { 3 };
    let px = photo(img.w, img.h, comps);
    let dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => img.w as i64,
        "Height" => img.h as i64,
        "ColorSpace" => if img.gray { "DeviceGray" } else { "DeviceRGB" },
        "BitsPerComponent" => 8,
    };
    match img.store {
        Store::Raw => Stream::new(dict, px).with_compression(false),
        Store::Flate => {
            let mut s = Stream::new(dict, px);
            s.compress().unwrap();
            s
        }
        Store::Jpeg(q) => {
            let mut d = dict;
            d.set("Filter", "DCTDecode");
            Stream::new(d, jpeg_bytes(&px, img.w, img.h, comps, q)).with_compression(false)
        }
    }
}

/// A document with `pages` text pages; page 1 also draws `image` (if any).
fn build_doc(pages: usize, image: Option<&TestImage>) -> (Document, Option<ObjectId>) {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
    });
    let image_id = image.map(|img| doc.add_object(image_stream(img)));
    let mut kids = Vec::new();
    for n in 0..pages {
        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 720.into()]),
            Operation::new(
                "Tj",
                vec![Object::string_literal(
                    format!("Page {} of a LostByte test document. ", n + 1).repeat(4),
                )],
            ),
            Operation::new("ET", vec![]),
        ];
        let mut xobjects = Dictionary::new();
        if let (0, Some(img), Some(id)) = (n, image, image_id) {
            xobjects.set("Im1", id);
            ops.extend([
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![
                        img.shown.0.into(),
                        0.into(),
                        0.into(),
                        img.shown.1.into(),
                        72.into(),
                        72.into(),
                    ],
                ),
                Operation::new("Do", vec!["Im1".into()]),
                Operation::new("Q", vec![]),
            ]);
        }
        // Uncompressed content: lossless repack has something to do.
        let content = Content { operations: ops }.encode().unwrap();
        let content_id =
            doc.add_object(Stream::new(dictionary! {}, content).with_compression(false));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content_id,
            "Resources" => dictionary! {
                "Font" => dictionary! { "F1" => font_id },
                "XObject" => xobjects,
            },
        });
        kids.push(page_id.into());
    }
    doc.objects.insert(
        pages_id,
        Object::Dictionary(
            dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => pages as i64 },
        ),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    (doc, image_id)
}

fn save(doc: &mut Document, dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    doc.save(&path).unwrap();
    path
}

fn no_qpdf(mode: PdfMode) -> PdfShrinker {
    PdfShrinker::new(PdfConfig {
        mode,
        use_qpdf: false,
        ..PdfConfig::default()
    })
}

fn have_qpdf(test: &str) -> Option<PdfShrinker> {
    let s = PdfShrinker::lossless();
    if s.qpdf().is_none() {
        eprintln!("{test}: skipped (qpdf not on PATH)");
        return None;
    }
    Some(s)
}

fn run(s: &PdfShrinker, input: &Path) -> Result<Candidate, Skip> {
    let out = temp_output_for(input);
    let r = s.shrink(input, &out);
    if let Ok(c) = &r {
        s.verify(input, &c.output).expect("verify");
        let (a, b) = (
            fs::metadata(input).unwrap().len(),
            fs::metadata(&c.output).unwrap().len(),
        );
        eprintln!(
            "{}: {} -> {} bytes ({:.1}% smaller)",
            input.file_name().unwrap().to_string_lossy(),
            a,
            b,
            100.0 * (1.0 - b as f64 / a as f64)
        );
    } else {
        assert!(
            !out.exists(),
            "failed shrink must not leave its output behind"
        );
    }
    r
}

/// The (only) image's dictionary; object ids do not survive a qpdf repack.
fn image_dict(path: &Path) -> Dictionary {
    let doc = Document::load(path).unwrap();
    doc.objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .find(|s| {
            s.dict
                .get(b"Subtype")
                .and_then(Object::as_name)
                .is_ok_and(|n| n == b"Image")
        })
        .map(|s| s.dict.clone())
        .expect("an image")
}

#[test]
fn accepts_pdf_extension_only() {
    let s = PdfShrinker::default();
    assert!(s.accepts(Path::new("a/b.PDF")));
    assert!(!s.accepts(Path::new("a/b.pdfx")));
    assert_eq!(s.name(), "pdf (lossless)");
    assert_eq!(PdfShrinker::images(150.0, 80).name(), "pdf (images)");
}

#[test]
fn lossless_with_lopdf_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let img = TestImage {
        w: 300,
        h: 300,
        gray: false,
        store: Store::Raw,
        shown: (216.0, 216.0),
    };
    let (mut doc, _) = build_doc(5, Some(&img));
    let input = save(&mut doc, dir.path(), "plain.pdf");
    let c = run(&no_qpdf(PdfMode::Lossless), &input).unwrap();
    assert!(!c.lossy);
    assert_eq!(Document::load(&c.output).unwrap().get_pages().len(), 5);
}

#[test]
fn lossless_with_qpdf() {
    let Some(s) = have_qpdf("lossless_with_qpdf") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let img = TestImage {
        w: 300,
        h: 300,
        gray: true,
        store: Store::Raw,
        shown: (216.0, 216.0),
    };
    let (mut doc, _) = build_doc(8, Some(&img));
    let input = save(&mut doc, dir.path(), "qpdf.pdf");
    let c = run(&s, &input).unwrap();
    assert!(!c.lossy);
    // Pixels are untouched: the image is still 300x300, losslessly compressed.
    let d = image_dict(&c.output);
    assert_eq!(d.get(b"Width").unwrap().as_i64().unwrap(), 300);
    assert_eq!(d.get(b"Filter").unwrap().as_name().unwrap(), b"FlateDecode");
}

#[test]
#[cfg(feature = "jpeg")]
fn images_mode_downsamples_high_dpi_image() {
    let dir = tempfile::tempdir().unwrap();
    // 1800 px across 3 inches = 600 dpi; target 150 dpi -> 450 px.
    let img = TestImage {
        w: 1800,
        h: 1200,
        gray: false,
        store: Store::Flate,
        shown: (216.0, 144.0),
    };
    let (mut doc, _) = build_doc(2, Some(&img));
    let input = save(&mut doc, dir.path(), "hidpi.pdf");
    for s in [
        no_qpdf(PdfMode::IMAGES_DEFAULT),
        PdfShrinker::images(150.0, 80),
    ] {
        let c = run(&s, &input).unwrap();
        assert!(c.lossy);
        let d = image_dict(&c.output);
        assert_eq!(d.get(b"Width").unwrap().as_i64().unwrap(), 450);
        assert_eq!(d.get(b"Height").unwrap().as_i64().unwrap(), 300);
        assert_eq!(d.get(b"Filter").unwrap().as_name().unwrap(), b"DCTDecode");
        assert_eq!(
            d.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceRGB"
        );
        fs::remove_file(&c.output).unwrap();
    }
}

#[test]
#[cfg(feature = "jpeg")]
fn images_mode_reencodes_high_quality_jpeg_at_low_dpi() {
    let dir = tempfile::tempdir().unwrap();
    // 600 px over 6 inches = 100 dpi: no downsampling, but q97 -> q80 is much smaller.
    let img = TestImage {
        w: 600,
        h: 400,
        gray: true,
        store: Store::Jpeg(97),
        shown: (432.0, 288.0),
    };
    let (mut doc, _) = build_doc(1, Some(&img));
    let input = save(&mut doc, dir.path(), "jpeg97.pdf");
    let c = run(&no_qpdf(PdfMode::IMAGES_DEFAULT), &input).unwrap();
    assert!(c.lossy);
    let d = image_dict(&c.output);
    assert_eq!(d.get(b"Width").unwrap().as_i64().unwrap(), 600);
    assert_eq!(
        d.get(b"ColorSpace").unwrap().as_name().unwrap(),
        b"DeviceGray"
    );
}

#[test]
#[cfg(feature = "jpeg")]
fn images_mode_leaves_low_quality_jpeg_and_falls_back_to_lossless() {
    let dir = tempfile::tempdir().unwrap();
    let img = TestImage {
        w: 600,
        h: 400,
        gray: false,
        store: Store::Jpeg(70),
        shown: (432.0, 288.0),
    };
    let (mut doc, _) = build_doc(3, Some(&img));
    let input = save(&mut doc, dir.path(), "jpeg70.pdf");
    let c = run(&no_qpdf(PdfMode::IMAGES_DEFAULT), &input).unwrap();
    assert!(
        !c.lossy,
        "no image changed, so only the lossless repack ran"
    );
}

#[test]
fn image_used_twice_keeps_resolution_for_the_larger_use() {
    let mut doc = build_doc(1, None).0;
    let img = TestImage {
        w: 1200,
        h: 1200,
        gray: true,
        store: Store::Raw,
        shown: (0.0, 0.0),
    };
    let id = doc.add_object(image_stream(&img));
    let page = *doc.get_pages().values().next().unwrap();
    // Drawn small (1 inch: 1200 dpi) and large (8 inches: 150 dpi) via a form XObject.
    let form = Content {
        operations: vec![
            Operation::new(
                "cm",
                vec![
                    576.into(),
                    0.into(),
                    0.into(),
                    576.into(),
                    0.into(),
                    0.into(),
                ],
            ),
            Operation::new("Do", vec!["Im1".into()]),
        ],
    };
    let form_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => id } },
        },
        form.encode().unwrap(),
    ));
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![72.into(), 0.into(), 0.into(), 72.into(), 0.into(), 0.into()],
            ),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
            Operation::new("Do", vec!["Fm1".into()]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let p = doc.get_dictionary_mut(page).unwrap();
    p.set("Contents", content_id);
    p.set(
        "Resources",
        dictionary! { "XObject" => dictionary! { "Im1" => id, "Fm1" => form_id } },
    );

    let places = placement::find_placements(&doc);
    let shown = places.get(id).unwrap();
    assert!((shown.width_pt - 576.0).abs() < 1e-6);
    let stats = images::rewrite_images(&mut doc, 150.0, 80);
    let d = &doc.get_object(id).unwrap().as_stream().unwrap().dict;
    // 1200 px / 8 in = 150 dpi: not above the threshold, so not downsampled.
    assert_eq!(d.get(b"Width").unwrap().as_i64().unwrap(), 1200);
    assert_eq!(stats.downsampled, 0);
}

#[test]
fn image_in_unwalked_resources_is_not_downsampled() {
    let (mut doc, id) = build_doc(
        1,
        Some(&TestImage {
            w: 1800,
            h: 1800,
            gray: true,
            store: Store::Raw,
            shown: (72.0, 72.0),
        }),
    );
    let id = id.unwrap();
    // Also used by a tiling pattern, whose content the walk does not follow.
    doc.add_object(Stream::new(
        dictionary! {
            "Type" => "Pattern", "PatternType" => 1,
            "Resources" => dictionary! { "XObject" => dictionary! { "Im9" => id } },
        },
        b"/Im9 Do".to_vec(),
    ));
    assert!(placement::find_placements(&doc).get(id).is_none());
    let stats = images::rewrite_images(&mut doc, 150.0, 80);
    assert_eq!(stats.downsampled, 0);
}

#[test]
#[cfg(feature = "jpeg")]
fn masked_indexed_and_soft_mask_images_are_left_alone() {
    let img = TestImage {
        w: 1800,
        h: 1800,
        gray: false,
        store: Store::Raw,
        shown: (72.0, 72.0),
    };
    // Indexed colour.
    let (mut doc, id) = build_doc(1, Some(&img));
    let s = doc
        .get_object_mut(id.unwrap())
        .unwrap()
        .as_stream_mut()
        .unwrap();
    s.dict.set(
        "ColorSpace",
        vec![
            "Indexed".into(),
            "DeviceRGB".into(),
            255.into(),
            Object::string_literal(vec![0u8; 768]),
        ],
    );
    assert_eq!(images::rewrite_images(&mut doc, 150.0, 80).changed(), 0);
    // Colour-key mask.
    let (mut doc, id) = build_doc(1, Some(&img));
    let s = doc
        .get_object_mut(id.unwrap())
        .unwrap()
        .as_stream_mut()
        .unwrap();
    s.dict.set(
        "Mask",
        vec![
            0.into(),
            10.into(),
            0.into(),
            10.into(),
            0.into(),
            10.into(),
        ],
    );
    assert_eq!(images::rewrite_images(&mut doc, 150.0, 80).changed(), 0);
    // An image with a soft mask: the base is rewritten, the mask itself is not.
    let (mut doc, id) = build_doc(1, Some(&img));
    let mask = TestImage {
        w: 1800,
        h: 1800,
        gray: true,
        store: Store::Raw,
        shown: (0.0, 0.0),
    };
    let mask_id = doc.add_object(image_stream(&mask));
    let s = doc
        .get_object_mut(id.unwrap())
        .unwrap()
        .as_stream_mut()
        .unwrap();
    s.dict.set("SMask", mask_id);
    let stats = images::rewrite_images(&mut doc, 150.0, 80);
    assert_eq!(stats.changed(), 1);
    let m = &doc.get_object(mask_id).unwrap().as_stream().unwrap().dict;
    assert_eq!(m.get(b"Width").unwrap().as_i64().unwrap(), 1800);
}

#[test]
fn signed_pdf_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, _) = build_doc(1, None);
    let sig = doc.add_object(dictionary! {
        "Type" => "Sig",
        "Filter" => "Adobe.PPKLite",
        "ByteRange" => vec![0.into(), 100.into(), 200.into(), 300.into()],
        "Contents" => Object::String(vec![0; 64], lopdf::StringFormat::Hexadecimal),
    });
    let field = doc.add_object(
        dictionary! { "FT" => "Sig", "T" => Object::string_literal("Sig1"), "V" => sig },
    );
    let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
    doc.get_dictionary_mut(root).unwrap().set(
        "AcroForm",
        dictionary! { "Fields" => vec![field.into()], "SigFlags" => 3 },
    );
    let input = save(&mut doc, dir.path(), "signed.pdf");
    for s in [no_qpdf(PdfMode::Lossless), no_qpdf(PdfMode::IMAGES_DEFAULT)] {
        match run(&s, &input) {
            Err(Skip::NotWorthIt(m)) => assert!(m.contains("signed"), "{m}"),
            other => panic!("expected a signed skip, got {other:?}"),
        }
    }
}

#[test]
fn encrypted_pdf_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    for (name, user_pw) in [("enc-open.pdf", ""), ("enc-pw.pdf", "secret")] {
        let (mut doc, _) = build_doc(1, None);
        let file_id = Object::String(
            b"0123456789abcdef".to_vec(),
            lopdf::StringFormat::Hexadecimal,
        );
        doc.trailer.set("ID", vec![file_id.clone(), file_id]);
        let state = EncryptionState::try_from(EncryptionVersion::V2 {
            document: &doc,
            owner_password: "owner",
            user_password: user_pw,
            key_length: 128,
            permissions: Permissions::all(),
        })
        .unwrap();
        doc.encrypt(&state).unwrap();
        let input = save(&mut doc, dir.path(), name);
        match run(&no_qpdf(PdfMode::Lossless), &input) {
            Err(Skip::NotWorthIt(m)) => assert!(m.contains("encrypted"), "{name}: {m}"),
            other => panic!("{name}: expected an encrypted skip, got {other:?}"),
        }
    }
}

#[test]
fn pdfa_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, _) = build_doc(1, None);
    let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:pdfaid="http://www.aiim.org/pdfa/ns/id/" pdfaid:part="2" pdfaid:conformance="B"/></rdf:RDF></x:xmpmeta>"#;
    let meta = doc.add_object(Stream::new(
        dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        xmp.to_vec(),
    ));
    let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
    doc.get_dictionary_mut(root).unwrap().set("Metadata", meta);
    let input = save(&mut doc, dir.path(), "pdfa.pdf");
    match run(&no_qpdf(PdfMode::Lossless), &input) {
        Err(Skip::NotWorthIt(m)) => assert!(m.contains("PDF/A"), "{m}"),
        other => panic!("expected a PDF/A skip, got {other:?}"),
    }
}

/// `bytes` with the one place that reads `from` replaced by `to`, of the same length.
fn damaged(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let at: Vec<usize> = (0..=bytes.len() - from.len()).filter(|&i| &bytes[i..i + from.len()] == from).collect();
    assert_eq!(at.len(), 1, "{}", String::from_utf8_lossy(from));
    let mut out = bytes.to_vec();
    out[at[0]..at[0] + to.len()].copy_from_slice(to);
    out
}

/// lopdf leaves out what it cannot read, so the new file would miss a font, a page's text, or
/// everything in an object stream, and nothing would say so.
#[test]
fn a_pdf_with_a_part_that_cannot_be_read_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, _) = build_doc(3, None);
    // One page's text has a length of its own that can be told apart.
    let text = *doc.objects.iter().find(|(_, o)| o.as_stream().is_ok()).unwrap().0;
    doc.get_object_mut(text).unwrap().as_stream_mut().unwrap().set_content(vec![b' '; 7777]);
    let mut whole = Vec::new();
    doc.save_to(&mut whole).unwrap();
    let mut packed = Vec::new();
    let options = lopdf::SaveOptions::builder().use_object_streams(true).use_xref_streams(true).build();
    doc.save_with_options(&mut packed, options).unwrap();
    let cut = packed.windows(7).position(|w| w == b"/ObjStm").expect("an object stream");
    let data = cut + packed[cut..].windows(7).position(|w| w == b"stream\n").unwrap() + 7;
    packed[data..data + 12].fill(0);

    let s = no_qpdf(PdfMode::Lossless);
    let input = dir.path().join("a.pdf");
    fs::write(&input, &whole).unwrap();
    run(&s, &input).expect("the whole one is shrunk");
    for (what, bytes) in [
        ("font", damaged(&whole, b"/BaseFont/Helvetica", b"/BaseFont(Helvetica")),
        ("text", damaged(&whole, b"/Length 7777", b"/Lengtx 7777")),
        ("object stream", packed),
    ] {
        fs::write(&input, &bytes).unwrap();
        let r = run(&s, &input);
        assert!(matches!(&r, Err(Skip::NotWorthIt(m)) if m.contains("cannot be read")), "{what}: {r:?}");
    }
}

/// The root can be all there is to notice it by.
#[test]
fn a_document_whose_every_object_is_lost_is_noticed() {
    let (mut doc, _) = build_doc(1, None);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    let mut doc = Document::load_mem(&bytes).unwrap();
    assert_eq!(inspect::unreadable_object(&doc), None);
    doc.objects.clear();
    assert!(inspect::unreadable_object(&doc).is_some());
}

#[test]
fn verify_rejects_a_page_that_lost_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, _) = build_doc(2, None);
    let input = save(&mut doc, dir.path(), "a.pdf");
    let text = *doc.objects.iter().find(|(_, o)| o.as_stream().is_ok()).unwrap().0;
    doc.get_object_mut(text).unwrap().as_stream_mut().unwrap().set_content(Vec::new());
    let output = save(&mut doc, dir.path(), "b.pdf");
    let e = no_qpdf(PdfMode::Lossless).verify(&input, &output).unwrap_err();
    assert!(e.contains("text or drawing changed"), "{e}");
}

#[test]
fn garbage_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("fake.pdf");
    fs::write(&input, b"this is not a pdf at all").unwrap();
    assert!(matches!(
        run(&no_qpdf(PdfMode::Lossless), &input),
        Err(Skip::Failed(_))
    ));
    let truncated = dir.path().join("trunc.pdf");
    let (mut doc, _) = build_doc(2, None);
    let full = save(&mut doc, dir.path(), "full.pdf");
    let bytes = fs::read(&full).unwrap();
    fs::write(&truncated, &bytes[..bytes.len() / 3]).unwrap();
    // A truncated file either fails to parse or is reported as damaged; never shrunk.
    assert!(run(&no_qpdf(PdfMode::Lossless), &truncated).is_err());
}

#[test]
fn verify_rejects_page_count_change_and_broken_output() {
    let dir = tempfile::tempdir().unwrap();
    let (mut a, _) = build_doc(3, None);
    let (mut b, _) = build_doc(2, None);
    let pa = save(&mut a, dir.path(), "a.pdf");
    let pb = save(&mut b, dir.path(), "b.pdf");
    let s = PdfShrinker::default();
    let e = s.verify(&pa, &pb).unwrap_err();
    assert!(e.contains("page count"), "{e}");
    let broken = dir.path().join("broken.pdf");
    fs::write(&broken, b"%PDF-1.7\nnothing").unwrap();
    assert!(s.verify(&pa, &broken).is_err());
}

#[test]
fn qpdf_check_catches_corrupt_stream() {
    let Some(s) = have_qpdf("qpdf_check_catches_corrupt_stream") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (mut doc, _) = build_doc(1, None);
    let page = *doc.get_pages().values().next().unwrap();
    let mut bad = Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        b"definitely not zlib".to_vec(),
    );
    bad.allows_compression = false;
    let bad_id = doc.add_object(bad);
    doc.get_dictionary_mut(page)
        .unwrap()
        .set("Contents", bad_id);
    let p = save(&mut doc, dir.path(), "bad.pdf");
    assert!(s.qpdf().unwrap().check(&p).is_err());
}

/// Manual check on real files: `LOSTBYTE_PDF_SAMPLES=a.pdf;b.pdf cargo test -p lostbyte-shrink
/// real_pdf_samples -- --ignored --nocapture`. Originals are copied first, never touched.
#[test]
#[ignore]
fn real_pdf_samples() {
    let Some(list) = std::env::var_os("LOSTBYTE_PDF_SAMPLES") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for (i, src) in std::env::split_paths(&list).enumerate() {
        let input = dir.path().join(format!(
            "{i}-{}",
            src.file_name().unwrap().to_string_lossy()
        ));
        fs::copy(&src, &input).unwrap();
        for s in [
            PdfShrinker::lossless(),
            no_qpdf(PdfMode::Lossless),
            PdfShrinker::new(PdfConfig {
                mode: PdfMode::IMAGES_DEFAULT,
                ..PdfConfig::default()
            }),
        ] {
            match run(&s, &input) {
                Ok(c) => {
                    eprintln!(
                        "  {} qpdf={} lossy={}",
                        s.name(),
                        s.qpdf().is_some(),
                        c.lossy
                    );
                    fs::remove_file(&c.output).unwrap();
                }
                Err(e) => eprintln!(
                    "{}: {} qpdf={}: {e}",
                    src.display(),
                    s.name(),
                    s.qpdf().is_some()
                ),
            }
        }
    }
}

#[test]
fn verify_rejects_changed_page_images() {
    let dir = tempfile::tempdir().unwrap();
    let img = TestImage {
        w: 300,
        h: 200,
        gray: true,
        store: Store::Raw,
        shown: (72.0, 72.0),
    };
    let (mut a, _) = build_doc(1, Some(&img));
    let (mut b, id) = build_doc(1, Some(&img));
    let s = b
        .get_object_mut(id.unwrap())
        .unwrap()
        .as_stream_mut()
        .unwrap();
    s.dict.set("Width", 200);
    let pa = save(&mut a, dir.path(), "a.pdf");
    let pb = save(&mut b, dir.path(), "b.pdf");
    let e = PdfShrinker::default().verify(&pa, &pb).unwrap_err();
    assert!(e.contains("aspect"), "{e}");
}

#[test]
fn placement_content_budget_accounts_for_newlines_and_marks_unknown() {
    let img = TestImage {
        w: 600,
        h: 600,
        gray: true,
        store: Store::Raw,
        shown: (72.0, 72.0),
    };
    let (mut doc, id) = build_doc(1, Some(&img));
    let id = id.unwrap();
    let page = *doc.get_pages().values().next().unwrap();
    let s1 = doc.add_object(Stream::new(dictionary! {}, b"q 72 0 0 72 0 0 cm".to_vec()));
    let s2 = doc.add_object(Stream::new(dictionary! {}, b"/Im0 Do Q".to_vec()));
    doc.get_dictionary_mut(page)
        .unwrap()
        .set("Contents", vec![Object::Reference(s1), Object::Reference(s2)]);
    let exact = "q 72 0 0 72 0 0 cm".len() + 1 + "/Im0 Do Q".len();
    let mut b_exact = exact;
    assert_eq!(placement::page_content_bounded(&doc, page, &mut b_exact).unwrap().len(), exact);
    assert_eq!(b_exact, 0);
    let mut b_short = exact - 1;
    assert!(placement::page_content_bounded(&doc, page, &mut b_short).is_none());
    let places = placement::find_placements_with_budget(&doc, exact - 1);
    assert!(places.get(id).is_none(), "budget exhaustion must mark image unknown");
}

#[test]
fn compare_page_images_handles_unsorted_and_narrow_strips() {
    let img_a = TestImage { w: 200, h: 4, gray: true, store: Store::Raw, shown: (72.0, 72.0) };
    let img_b = TestImage { w: 100, h: 100, gray: true, store: Store::Raw, shown: (72.0, 72.0) };
    let (mut doc_a, _) = build_doc(1, None);
    let (mut doc_b, _) = build_doc(1, None);
    let ia1 = doc_a.add_object(image_stream(&img_a));
    let ia2 = doc_a.add_object(image_stream(&img_b));
    let page_a = *doc_a.get_pages().values().next().unwrap();
    doc_a.get_dictionary_mut(page_a).unwrap().set(
        "Resources",
        dictionary! { "XObject" => dictionary! { "ImZ" => ia2, "ImA" => ia1 } },
    );

    // Narrow strip with 1-pixel height rounding (200x4 -> 150x3 vs 150x4) and reversed dict order.
    let img_a_narrow = TestImage { w: 200, h: 5, gray: true, store: Store::Raw, shown: (72.0, 72.0) };
    let ib1 = doc_b.add_object(image_stream(&img_a_narrow));
    let ib2 = doc_b.add_object(image_stream(&img_b));
    let page_b = *doc_b.get_pages().values().next().unwrap();
    doc_b.get_dictionary_mut(page_b).unwrap().set(
        "Resources",
        dictionary! { "XObject" => dictionary! { "ImA" => ib1, "ImZ" => ib2 } },
    );
    inspect::compare_page_images(&doc_a, &doc_b).expect("unsorted keys and narrow strip rounding should pass");
}

#[test]
fn indirect_form_matrix_is_resolved() {
    let img = TestImage { w: 1200, h: 1200, gray: true, store: Store::Raw, shown: (72.0, 72.0) };
    let (mut doc, _) = build_doc(1, None);
    let id = doc.add_object(image_stream(&img));
    let page = *doc.get_pages().values().next().unwrap();
    let mat_id = doc.add_object(Object::Array(vec![
        2.into(), 0.into(), 0.into(), 2.into(), 0.into(), 0.into(),
    ]));
    let form = Content {
        operations: vec![
            Operation::new("cm", vec![72.into(), 0.into(), 0.into(), 72.into(), 0.into(), 0.into()]),
            Operation::new("Do", vec!["Im1".into()]),
        ],
    };
    let form_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 500.into(), 500.into()],
            "Matrix" => mat_id,
            "Resources" => dictionary! { "XObject" => dictionary! { "Im1" => id } },
        },
        form.encode().unwrap(),
    ));
    let content_id = doc.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let p = doc.get_dictionary_mut(page).unwrap();
    p.set("Contents", content_id);
    p.set("Resources", dictionary! { "XObject" => dictionary! { "Fm1" => form_id } });
    let shown = placement::find_placements(&doc).get(id).expect("indirect Matrix should resolve");
    assert!((shown.width_pt - 144.0).abs() < 1e-6, "{shown:?}");
    assert!((shown.height_pt - 144.0).abs() < 1e-6, "{shown:?}");
}
