use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Cursor, Write as _};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use cfb::CompoundFile;
use image::{ImageBuffer, ImageFormat, Rgb};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream, StringFormat};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// NFC-normalized Turkish sample text covering all 6 Turkish diacritics plus uppercase `İ`.
pub const TURKISH_SAMPLE_TEXT: &str =
    "İstanbul Üniversitesi Şubesi — Öğrenci İşleri Çağrı FAT-2026-0091 ĞÜŞİÖÇ ğüşıöç";

/// Decomposed NFD Turkish text for testing NFC normalization in ingestion/RAG.
pub const TURKISH_NFD_TEXT: &str = "I\u{0307}stanbul u\u{0308}niversite";

/// Readable multi-word digital PDF sample page (>= 20 chars so `is_gibberish` treats it as digital).
pub const DIGITAL_PDF_SAMPLE_PAGE: &str =
    "Axiom Digital Invoice 2026 Approval Summary Reference Number 482910";

/// Generates a deterministic multi-page digital PDF (PDF 1.5, Helvetica WinAnsiEncoding).
pub fn pdf_digital(pages: &[&str]) -> Vec<u8> {
    let page_texts: Vec<&str> = if pages.is_empty() { vec![""] } else { pages.to_vec() };
    let mut doc = Document::with_version("1.5");

    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! {
            "F1" => font_id,
        },
    });

    let mut page_ids = Vec::with_capacity(page_texts.len());
    for text in &page_texts {
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![72.into(), 750.into()]),
                Operation::new("Tj", vec![Object::string_literal(*text)]),
                Operation::new("ET", vec![]),
            ],
        };
        let encoded_content = content.encode().expect("encode PDF content");
        let content_id = doc.add_object(Stream::new(dictionary! {}, encoded_content));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => resources_id,
            "Contents" => content_id,
        });
        page_ids.push(page_id);
    }

    let kids: Vec<Object> = page_ids.iter().copied().map(Object::Reference).collect();
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => page_ids.len() as i64,
        }),
    );

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save digital PDF");
    out
}

/// Generates a deterministic single-page PDF with a `/Type0` Identity-H font and `/ToUnicode` CMap
/// so Turkish UTF-8 characters extract cleanly.
pub fn pdf_digital_turkish(text: &str) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();

    let mut char_to_gid: BTreeMap<char, u16> = BTreeMap::new();
    let mut gid_to_char: Vec<(u16, char)> = Vec::new();
    let mut next_gid: u16 = 1;
    let mut hex_bytes = Vec::with_capacity(text.chars().count() * 2);

    for ch in text.chars() {
        let gid = *char_to_gid.entry(ch).or_insert_with(|| {
            let assigned = next_gid;
            next_gid = next_gid.saturating_add(1);
            gid_to_char.push((assigned, ch));
            assigned
        });
        hex_bytes.extend_from_slice(&gid.to_be_bytes());
    }

    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n\
         <0000> <FFFF>\n\
         endcodespacerange\n",
    );

    for chunk in gid_to_char.chunks(100) {
        let _ = writeln!(&mut cmap, "{} beginbfchar", chunk.len());
        for &(gid, ch) in chunk {
            let mut utf16 = [0u16; 2];
            let units = ch.encode_utf16(&mut utf16);
            let mut hex_uni = String::new();
            for u in units.iter() {
                let _ = write!(&mut hex_uni, "{:04X}", u);
            }
            let _ = writeln!(&mut cmap, "<{:04X}> <{}>", gid, hex_uni);
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");

    let to_unicode_id = doc.add_object(Stream::new(dictionary! {}, cmap.into_bytes()));

    let font_desc_id = doc.add_object(dictionary! {
        "Type" => "FontDescriptor",
        "FontName" => "AxiomTurkishMock",
        "Flags" => 4,
        "FontBBox" => vec![0.into(), (-200).into(), 1000.into(), 900.into()],
        "ItalicAngle" => 0,
        "Ascent" => 800,
        "Descent" => -200,
        "CapHeight" => 700,
        "StemV" => 80,
    });

    let cid_font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "AxiomTurkishMock",
        "CIDSystemInfo" => dictionary! {
            "Registry" => Object::string_literal("Adobe"),
            "Ordering" => Object::string_literal("Identity"),
            "Supplement" => 0,
        },
        "FontDescriptor" => font_desc_id,
        "DW" => 600,
    });

    let type0_font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "AxiomTurkishMock",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid_font_id.into()],
        "ToUnicode" => to_unicode_id,
    });

    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! {
            "F1" => type0_font_id,
        },
    });

    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 750.into()]),
            Operation::new(
                "Tj",
                vec![Object::String(hex_bytes, StringFormat::Hexadecimal)],
            ),
            Operation::new("ET", vec![]),
        ],
    };
    let encoded_content = content.encode().expect("encode Turkish PDF content");
    let content_id = doc.add_object(Stream::new(dictionary! {}, encoded_content));

    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save Turkish PDF");
    out
}

/// Generates a single-page PDF with `/Rotate` set to `angle` (e.g., 90, 180, 270).
pub fn pdf_rotated_page(angle: i64, text: &str) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! {
            "F1" => font_id,
        },
    });
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 750.into()]),
            Operation::new("Tj", vec![Object::string_literal(text)]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        content.encode().expect("encode rotated PDF"),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Rotate" => angle,
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save rotated PDF");
    out
}

/// Generates a 2-page PDF: Page 1 has an empty content stream (blank),
/// Page 2 embeds a 120x60 RGB `/Image` XObject (`Im1`) with high-contrast dark stripes.
pub fn pdf_with_blank_and_image_pages() -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();

    // Page 1: blank
    let blank_content_id = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
    let page1_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => dictionary! {},
        "Contents" => blank_content_id,
    });

    // Page 2: 120x60 DeviceRGB Image XObject
    let width: usize = 120;
    let height: usize = 60;
    let mut rgb = vec![255u8; width * height * 3];
    for y in 0..height {
        for x in 0..width {
            if (10..50).contains(&y) && (12..108).contains(&x) && (y % 8 < 3 || x % 14 < 3) {
                let idx = (y * width + x) * 3;
                rgb[idx] = 10;
                rgb[idx + 1] = 10;
                rgb[idx + 2] = 10;
            }
        }
    }

    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => width as i64,
            "Height" => height as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        rgb,
    ));

    let page2_content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    120.into(),
                    0.into(),
                    0.into(),
                    60.into(),
                    72.into(),
                    650.into(),
                ],
            ),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
        ],
    };
    let page2_content_id = doc.add_object(Stream::new(
        dictionary! {},
        page2_content.encode().expect("encode image page content"),
    ));
    let page2_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => dictionary! {},
        "Contents" => page2_content_id,
    });
    doc.add_xobject(page2_id, b"Im1", img_id)
        .expect("attach Im1 XObject to page 2");

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page1_id.into(), page2_id.into()],
            "Count" => 2,
        }),
    );

    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save blank+image PDF");
    out
}

/// Returns intentionally malformed/truncated PDF bytes for negative extraction tests.
pub fn pdf_corrupt() -> Vec<u8> {
    b"%PDF-1.5\n1 0 obj\n<< /Type /Catalog /Pages 999 0 R >>\nendobj\n%%CORRUPT-TRUNCATED"
        .to_vec()
}

fn build_striped_rgb(width: u32, height: u32) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
    ImageBuffer::from_fn(width, height, |x, y| {
        let in_margin = x >= width / 10
            && x < width.saturating_sub(width / 10)
            && y >= height / 6
            && y < height.saturating_sub(height / 6);
        let is_bar = in_margin && (y % 10 < 4 || x % 18 < 3);
        if is_bar {
            Rgb([0, 0, 0])
        } else {
            Rgb([255, 255, 255])
        }
    })
}

/// Generates a deterministic PNG with crisp black bars on white background (high ink density).
pub fn png_text_card(width: u32, height: u32) -> Vec<u8> {
    let img = build_striped_rgb(width, height);
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("encode PNG text card");
    buf
}

/// Generates a solid white PNG (zero ink density).
pub fn png_blank_white(width: u32, height: u32) -> Vec<u8> {
    let img = ImageBuffer::from_pixel(width, height, Rgb([255u8, 255u8, 255u8]));
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("encode blank white PNG");
    buf
}

/// Generates a deterministic TIFF with high-contrast dark stripes on white background.
pub fn tiff_sample(width: u32, height: u32) -> Vec<u8> {
    let img = build_striped_rgb(width, height);
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Tiff)
        .expect("encode TIFF sample");
    buf
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Generates a valid minimal `.docx` OOXML ZIP archive containing `paragraphs`.
pub fn docx_sample(paragraphs: &[&str]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
        zip.start_file("[Content_Types].xml", opts)
            .expect("docx content types");
        zip.write_all(content_types.as_bytes()).expect("write");

        let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
        zip.start_file("_rels/.rels", opts).expect("docx rels");
        zip.write_all(rels.as_bytes()).expect("write");

        let mut doc_xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
"#,
        );
        for p in paragraphs {
            let _ = writeln!(
                &mut doc_xml,
                "    <w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
                xml_escape(p)
            );
        }
        doc_xml.push_str("  </w:body>\n</w:document>");

        zip.start_file("word/document.xml", opts)
            .expect("docx document.xml");
        zip.write_all(doc_xml.as_bytes()).expect("write");
        zip.finish().expect("finish docx zip");
    }
    cursor.into_inner()
}

fn col_index_to_letters(mut col: usize) -> String {
    let mut chars = Vec::new();
    loop {
        let rem = col % 26;
        chars.push((b'A' + rem as u8) as char);
        if col < 26 {
            break;
        }
        col = (col / 26) - 1;
    }
    chars.into_iter().rev().collect()
}

/// Generates a valid `.xlsx` OOXML ZIP archive compatible with `calamine`.
pub fn xlsx_sample(sheets: &[(&str, Vec<Vec<&str>>)]) -> Vec<u8> {
    let default_sheets;
    let sheet_list: &[(&str, Vec<Vec<&str>>)] = if sheets.is_empty() {
        default_sheets = [("Sheet1", vec![vec!["Empty"]])];
        &default_sheets
    } else {
        sheets
    };

    let mut shared_strings: Vec<String> = Vec::new();
    let mut string_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    let mut intern = |s: &str| -> usize {
        if let Some(&idx) = string_to_idx.get(s) {
            return idx;
        }
        let idx = shared_strings.len();
        shared_strings.push(s.to_string());
        string_to_idx.insert(s.to_string(), idx);
        idx
    };

    let mut sheet_cell_indices: Vec<Vec<Vec<usize>>> = Vec::with_capacity(sheet_list.len());
    for (_, rows) in sheet_list {
        let mut row_idxs = Vec::with_capacity(rows.len());
        for row in rows {
            let mut cell_idxs = Vec::with_capacity(row.len());
            for cell in row {
                cell_idxs.push(intern(cell));
            }
            row_idxs.push(cell_idxs);
        }
        sheet_cell_indices.push(row_idxs);
    }

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let mut content_types = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/>
"#,
        );
        for i in 1..=sheet_list.len() {
            let _ = writeln!(
                &mut content_types,
                "  <Override PartName=\"/xl/worksheets/sheet{i}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"
            );
        }
        content_types.push_str("</Types>");
        zip.start_file("[Content_Types].xml", opts).expect("ct");
        zip.write_all(content_types.as_bytes()).expect("write");

        let root_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        zip.start_file("_rels/.rels", opts).expect("rels");
        zip.write_all(root_rels.as_bytes()).expect("write");

        let mut wb_rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
"#,
        );
        for i in 1..=sheet_list.len() {
            let _ = writeln!(
                &mut wb_rels,
                "  <Relationship Id=\"rId{i}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{i}.xml\"/>"
            );
        }
        let strings_rid = sheet_list.len() + 1;
        let _ = writeln!(
            &mut wb_rels,
            "  <Relationship Id=\"rId{strings_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/>"
        );
        wb_rels.push_str("</Relationships>");
        zip.start_file("xl/_rels/workbook.xml.rels", opts)
            .expect("wb rels");
        zip.write_all(wb_rels.as_bytes()).expect("write");

        let mut wb_xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
"#,
        );
        for (idx, (name, _)) in sheet_list.iter().enumerate() {
            let i = idx + 1;
            let _ = writeln!(
                &mut wb_xml,
                "    <sheet name=\"{}\" sheetId=\"{i}\" r:id=\"rId{i}\"/>",
                xml_escape(name)
            );
        }
        wb_xml.push_str("  </sheets>\n</workbook>");
        zip.start_file("xl/workbook.xml", opts).expect("wb");
        zip.write_all(wb_xml.as_bytes()).expect("write");

        let mut sst_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" count=\"{0}\" uniqueCount=\"{0}\">\n",
            shared_strings.len()
        );
        for s in &shared_strings {
            let _ = writeln!(
                &mut sst_xml,
                "  <si><t xml:space=\"preserve\">{}</t></si>",
                xml_escape(s)
            );
        }
        sst_xml.push_str("</sst>");
        zip.start_file("xl/sharedStrings.xml", opts).expect("sst");
        zip.write_all(sst_xml.as_bytes()).expect("write");

        for (idx, row_idxs) in sheet_cell_indices.iter().enumerate() {
            let i = idx + 1;
            let mut sheet_xml = String::from(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
"#,
            );
            for (r_idx, cells) in row_idxs.iter().enumerate() {
                let row_num = r_idx + 1;
                let _ = writeln!(&mut sheet_xml, "    <row r=\"{row_num}\">");
                for (c_idx, ss_idx) in cells.iter().enumerate() {
                    let cell_ref = format!("{}{}", col_index_to_letters(c_idx), row_num);
                    let _ = writeln!(
                        &mut sheet_xml,
                        "      <c r=\"{cell_ref}\" t=\"s\"><v>{ss_idx}</v></c>"
                    );
                }
                sheet_xml.push_str("    </row>\n");
            }
            sheet_xml.push_str("  </sheetData>\n</worksheet>");
            zip.start_file(format!("xl/worksheets/sheet{i}.xml"), opts)
                .expect("sheet");
            zip.write_all(sheet_xml.as_bytes()).expect("write");
        }

        zip.finish().expect("finish xlsx");
    }
    cursor.into_inner()
}

/// Generates a valid OpenDocument Text (`.odt`) ZIP archive with `Stored` `mimetype` first.
pub fn odt_sample(paragraphs: &[&str]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).expect("odt mimetype");
        zip.write_all(b"application/vnd.oasis.opendocument.text")
            .expect("write");

        let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2">
  <manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/>
  <manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>"#;
        zip.start_file("META-INF/manifest.xml", deflated)
            .expect("odt manifest");
        zip.write_all(manifest.as_bytes()).expect("write");

        let mut content = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content
  xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
  office:version="1.2">
  <office:body>
    <office:text>
"#,
        );
        for p in paragraphs {
            let _ = writeln!(&mut content, "      <text:p>{}</text:p>", xml_escape(p));
        }
        content.push_str("    </office:text>\n  </office:body>\n</office:document-content>");

        zip.start_file("content.xml", deflated)
            .expect("odt content");
        zip.write_all(content.as_bytes()).expect("write");
        zip.finish().expect("finish odt");
    }
    cursor.into_inner()
}

/// Generates a valid RTF document containing [`TURKISH_SAMPLE_TEXT`] encoded with `\uN?` escapes.
pub fn rtf_sample_turkish() -> Vec<u8> {
    let mut out = String::from(r"{\rtf1\ansi\ansicpg1254\deff0{\fonttbl{\f0 Arial;}}\f0\fs24 ");
    for ch in TURKISH_SAMPLE_TEXT.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            c if (c as u32) <= 127 => out.push(c),
            c => {
                let code = c as u32;
                let signed = if code > 32767 {
                    (code as i32) - 65536
                } else {
                    code as i32
                };
                let _ = write!(&mut out, r"\u{}?", signed);
            }
        }
    }
    out.push('}');
    out.into_bytes()
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(s.len() * 2);
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Generates a valid Outlook `.msg` OLE2 Compound Binary File with UTF-16LE MAPI streams
/// and an optional attachment sub-storage.
pub fn msg_sample(
    subject: &str,
    sender_name: &str,
    sender_email: &str,
    body: &str,
    attachment: Option<(&str, &[u8])>,
) -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut comp = CompoundFile::create(cursor).expect("create cfb");

    let streams = [
        ("/__substg1.0_0037001F", encode_utf16le(subject)),
        ("/__substg1.0_0C1A001F", encode_utf16le(sender_name)),
        ("/__substg1.0_0C1F001F", encode_utf16le(sender_email)),
        ("/__substg1.0_1000001F", encode_utf16le(body)),
    ];
    for (path, data) in streams {
        let mut s = comp.create_stream(path).expect("create MAPI stream");
        s.write_all(&data).expect("write MAPI stream");
    }

    if let Some((filename, bytes)) = attachment {
        comp.create_storage("/__attach_version1.0_#00000000")
            .expect("create attachment storage");
        {
            let mut name_stream = comp
                .create_stream("/__attach_version1.0_#00000000/__substg1.0_3707001F")
                .expect("create attach filename stream");
            name_stream
                .write_all(&encode_utf16le(filename))
                .expect("write attach filename");
        }
        {
            let mut bin_stream = comp
                .create_stream("/__attach_version1.0_#00000000/__substg1.0_37010102")
                .expect("create attach data stream");
            bin_stream.write_all(bytes).expect("write attach data");
        }
    }

    comp.flush().expect("flush cfb");
    comp.into_inner().into_inner()
}

/// Attachment specification for [`eml_multipart`].
#[derive(Debug, Clone)]
pub struct EmlAttachment<'a> {
    pub filename: &'a str,
    pub content_type: &'a str,
    pub bytes: &'a [u8],
    pub content_id: Option<&'a str>,
}

fn encode_rfc2047_subject(subject: &str) -> String {
    if subject.is_ascii() {
        subject.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", BASE64_STANDARD.encode(subject.as_bytes()))
    }
}

fn wrap_base64_76(bytes: &[u8]) -> String {
    let encoded = BASE64_STANDARD.encode(bytes);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 * 2 + 2);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 ascii"));
        out.push_str("\r\n");
    }
    out
}

/// Generates a deterministic RFC 5322 + MIME multipart `.eml` message.
pub fn eml_multipart(
    from: &str,
    to: &str,
    subject: &str,
    text_body: &str,
    html_body: Option<&str>,
    list_unsub: Option<&str>,
    attachments: &[EmlAttachment<'_>],
) -> Vec<u8> {
    let mixed_boundary = "----=_AxiomMixedBoundary_001";
    let alt_boundary = "----=_AxiomAltBoundary_002";

    let mut msg = String::new();
    let _ = writeln!(&mut msg, "From: {from}\r");
    let _ = writeln!(&mut msg, "To: {to}\r");
    let _ = writeln!(&mut msg, "Subject: {}\r", encode_rfc2047_subject(subject));
    let _ = writeln!(
        &mut msg,
        "Date: Sat, 05 Dec 2026 12:00:00 +0000\r"
    );
    let _ = writeln!(
        &mut msg,
        "Message-ID: <axiom-e2e-{}@example.com>\r",
        crate::harness::sha256_hex(subject.as_bytes())
            .chars()
            .take(12)
            .collect::<String>()
    );
    if let Some(unsub) = list_unsub {
        let _ = writeln!(&mut msg, "List-Unsubscribe: <{unsub}>\r");
    }
    let _ = writeln!(&mut msg, "MIME-Version: 1.0\r");
    let _ = writeln!(
        &mut msg,
        "Content-Type: multipart/mixed; boundary=\"{mixed_boundary}\"\r"
    );
    msg.push_str("\r\n");

    // Alternative body part
    let _ = writeln!(&mut msg, "--{mixed_boundary}\r");
    if let Some(html) = html_body {
        let _ = writeln!(
            &mut msg,
            "Content-Type: multipart/alternative; boundary=\"{alt_boundary}\"\r"
        );
        msg.push_str("\r\n");

        let _ = writeln!(&mut msg, "--{alt_boundary}\r");
        msg.push_str("Content-Type: text/plain; charset=utf-8\r\n");
        msg.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
        msg.push_str(&wrap_base64_76(text_body.as_bytes()));

        let _ = writeln!(&mut msg, "--{alt_boundary}\r");
        msg.push_str("Content-Type: text/html; charset=utf-8\r\n");
        msg.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
        msg.push_str(&wrap_base64_76(html.as_bytes()));

        let _ = writeln!(&mut msg, "--{alt_boundary}--\r");
    } else {
        msg.push_str("Content-Type: text/plain; charset=utf-8\r\n");
        msg.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
        msg.push_str(&wrap_base64_76(text_body.as_bytes()));
    }

    // Attachments
    for att in attachments {
        let _ = writeln!(&mut msg, "--{mixed_boundary}\r");
        let _ = writeln!(
            &mut msg,
            "Content-Type: {}; name=\"{}\"\r",
            att.content_type, att.filename
        );
        msg.push_str("Content-Transfer-Encoding: base64\r\n");
        if let Some(cid) = att.content_id {
            let _ = writeln!(
                &mut msg,
                "Content-Disposition: inline; filename=\"{}\"\r",
                att.filename
            );
            let clean_cid = cid.trim_start_matches('<').trim_end_matches('>');
            let _ = writeln!(&mut msg, "Content-ID: <{clean_cid}>\r");
        } else {
            let _ = writeln!(
                &mut msg,
                "Content-Disposition: attachment; filename=\"{}\"\r",
                att.filename
            );
        }
        msg.push_str("\r\n");
        msg.push_str(&wrap_base64_76(att.bytes));
    }

    let _ = writeln!(&mut msg, "--{mixed_boundary}--\r");
    msg.into_bytes()
}

/// Variant of `eml_multipart` whose `Date:` header is set to `Utc::now()` (within the 4h recency window).
pub fn eml_multipart_recent(
    from: &str,
    to: &str,
    subject: &str,
    text_body: &str,
    html_body: Option<&str>,
    list_unsub: Option<&str>,
    attachments: &[EmlAttachment<'_>],
) -> Vec<u8> {
    let raw = eml_multipart(
        from,
        to,
        subject,
        text_body,
        html_body,
        list_unsub,
        attachments,
    );
    let s = String::from_utf8(raw).expect("eml utf8");
    let now_rfc2822 = chrono::Utc::now().to_rfc2822();
    s.replacen(
        "Date: Sat, 05 Dec 2026 12:00:00 +0000",
        &format!("Date: {now_rfc2822}"),
        1,
    )
    .into_bytes()
}

/// Generates a standard deflated ZIP archive containing `entries`.
pub fn zip_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in entries {
            zip.start_file(*name, opts).expect("start zip entry");
            zip.write_all(bytes).expect("write zip entry");
        }
        zip.finish().expect("finish zip");
    }
    cursor.into_inner()
}

/// Generates a ZIP archive containing `safe_entry` plus a malicious `"../../etc/passwd"` Zip-Slip entry.
pub fn zip_slip_archive(safe_entry: (&str, &[u8]), evil_payload: &[u8]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file(safe_entry.0, opts)
            .expect("start safe zip entry");
        zip.write_all(safe_entry.1).expect("write safe zip entry");

        // `start_file` preserves path traversal segments verbatim unlike `start_file_from_path`.
        zip.start_file("../../etc/passwd", opts)
            .expect("start zip-slip entry");
        zip.write_all(evil_payload).expect("write zip-slip entry");
        zip.finish().expect("finish zip-slip archive");
    }
    cursor.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{open_workbook_from_rs, Data, Reader, Xlsx};
    use image::GenericImageView;
    use quick_xml::events::Event;
    use quick_xml::Reader as XmlReader;
    use std::io::Read as _;
    use unicode_normalization::is_nfc;
    use zip::ZipArchive;

    #[test]
    fn test_turkish_sample_is_nfc() {
        assert!(
            is_nfc(TURKISH_SAMPLE_TEXT),
            "TURKISH_SAMPLE_TEXT must be Unicode NFC"
        );
        assert!(
            !is_nfc(TURKISH_NFD_TEXT),
            "TURKISH_NFD_TEXT must remain decomposed NFD"
        );
    }

    #[test]
    fn test_pdf_digital_and_rotated() {
        let bytes = pdf_digital(&[
            DIGITAL_PDF_SAMPLE_PAGE,
            "Second page with sufficient readable text content",
        ]);
        let doc = Document::load_mem(&bytes).expect("load digital pdf");
        let pages = doc.get_pages();
        assert_eq!(pages.len(), 2);

        let page1_id = pages[&1];
        let content_bytes = doc.get_page_content(page1_id);
        let content_str = String::from_utf8_lossy(&content_bytes);
        assert!(content_str.contains("Axiom Digital Invoice 2026"));

        let rotated = pdf_rotated_page(90, DIGITAL_PDF_SAMPLE_PAGE);
        let rdoc = Document::load_mem(&rotated).expect("load rotated pdf");
        let rpage_id = rdoc.get_pages()[&1];
        let rdict = rdoc
            .get_object(rpage_id)
            .expect("page obj")
            .as_dict()
            .expect("page dict");
        let rotate = rdict.get(b"Rotate").expect("Rotate key").as_i64().expect("i64");
        assert_eq!(rotate, 90);
    }

    #[test]
    fn test_pdf_turkish_cmap() {
        let bytes = pdf_digital_turkish(TURKISH_SAMPLE_TEXT);
        let doc = Document::load_mem(&bytes).expect("load turkish pdf");
        assert_eq!(doc.get_pages().len(), 1);

        let has_to_unicode = doc.objects.values().any(|obj| {
            obj.as_dict()
                .map(|d| d.has(b"ToUnicode"))
                .unwrap_or(false)
        });
        assert!(has_to_unicode, "expected /ToUnicode CMap reference in PDF");

        let has_cmap_stream = doc.objects.values().any(|obj| {
            obj.as_stream()
                .map(|s| String::from_utf8_lossy(&s.content).contains("beginbfchar"))
                .unwrap_or(false)
        });
        assert!(has_cmap_stream, "expected beginbfchar CMap stream");
    }

    #[test]
    fn test_pdf_with_blank_and_image_pages() {
        let bytes = pdf_with_blank_and_image_pages();
        let doc = Document::load_mem(&bytes).expect("load blank+image pdf");
        let pages = doc.get_pages();
        assert_eq!(pages.len(), 2);

        let p1_content = doc.get_page_content(pages[&1]);
        assert!(
            p1_content.iter().all(|b| b.is_ascii_whitespace()),
            "page 1 should have empty content stream, got {:?}",
            String::from_utf8_lossy(&p1_content)
        );

        let p2_dict = doc
            .get_object(pages[&2])
            .expect("p2")
            .as_dict()
            .expect("p2 dict");
        let res_ref = p2_dict.get(b"Resources").expect("Resources");
        let res_dict = match res_ref {
            Object::Reference(id) => doc.get_object(*id).expect("res").as_dict().expect("dict"),
            Object::Dictionary(d) => d,
            _ => panic!("unexpected Resources type"),
        };
        let xobj_dict = res_dict
            .get(b"XObject")
            .expect("XObject")
            .as_dict()
            .expect("xobj dict");
        let im1_id = xobj_dict
            .get(b"Im1")
            .expect("Im1")
            .as_reference()
            .expect("Im1 ref");
        let im1_stream = doc
            .get_object(im1_id)
            .expect("im1")
            .as_stream()
            .expect("stream");
        assert_eq!(
            im1_stream.dict.get(b"Subtype").unwrap().as_name().unwrap(),
            b"Image"
        );
        assert_eq!(
            im1_stream.dict.get(b"Width").unwrap().as_i64().unwrap(),
            120
        );
        assert_eq!(
            im1_stream.dict.get(b"Height").unwrap().as_i64().unwrap(),
            60
        );
    }

    #[test]
    fn test_pdf_corrupt_is_invalid() {
        let bytes = pdf_corrupt();
        assert!(bytes.starts_with(b"%PDF-"));
        assert!(Document::load_mem(&bytes).is_err());
    }

    #[test]
    fn test_png_and_tiff_generators() {
        let card = png_text_card(200, 100);
        let blank = png_blank_white(200, 100);
        let tiff = tiff_sample(160, 80);

        let card_img =
            image::load_from_memory_with_format(&card, ImageFormat::Png).expect("decode card png");
        assert_eq!(card_img.dimensions(), (200, 100));
        let dark_pixels = card_img
            .to_rgb8()
            .pixels()
            .filter(|p| p[0] < 100 && p[1] < 100 && p[2] < 100)
            .count();
        assert!(
            dark_pixels > (200 * 100) / 20,
            "expected >5% dark pixels in png_text_card, got {dark_pixels}"
        );

        let blank_img =
            image::load_from_memory_with_format(&blank, ImageFormat::Png).expect("decode blank png");
        assert_eq!(blank_img.dimensions(), (200, 100));
        let blank_dark = blank_img
            .to_rgb8()
            .pixels()
            .filter(|p| p[0] < 250 || p[1] < 250 || p[2] < 250)
            .count();
        assert_eq!(blank_dark, 0);

        let tiff_img =
            image::load_from_memory_with_format(&tiff, ImageFormat::Tiff).expect("decode tiff");
        assert_eq!(tiff_img.dimensions(), (160, 80));
    }

    #[test]
    fn test_docx_sample() {
        let bytes = docx_sample(&[TURKISH_SAMPLE_TEXT, "Second & <escaped> paragraph"]);
        let mut archive = ZipArchive::new(Cursor::new(bytes)).expect("open docx zip");
        let mut doc_xml = String::new();
        archive
            .by_name("word/document.xml")
            .expect("word/document.xml")
            .read_to_string(&mut doc_xml)
            .expect("read document.xml");

        let mut reader = XmlReader::from_str(&doc_xml);
        let mut extracted = String::new();
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Text(e)) => {
                    extracted.push_str(&e.unescape().expect("unescape xml"));
                    extracted.push('\n');
                }
                Ok(Event::Eof) => break,
                Err(e) => panic!("XML parse error: {e}"),
                _ => {}
            }
            buf.clear();
        }
        assert!(extracted.contains(TURKISH_SAMPLE_TEXT));
        assert!(extracted.contains("Second & <escaped> paragraph"));
    }

    #[test]
    fn test_xlsx_sample() {
        let bytes = xlsx_sample(&[
            (
                "Faturalar",
                vec![
                    vec!["Kod", "Açıklama"],
                    vec!["FAT-2026-0091", TURKISH_SAMPLE_TEXT],
                ],
            ),
            ("Özet", vec![vec!["Toplam", "100"]]),
        ]);

        let mut wb: Xlsx<_> = open_workbook_from_rs(Cursor::new(bytes)).expect("open xlsx");
        let names = wb.sheet_names();
        assert_eq!(names, vec!["Faturalar".to_string(), "Özet".to_string()]);

        let range = wb.worksheet_range("Faturalar").expect("range");
        assert_eq!(
            range.get((1, 0)),
            Some(&Data::String("FAT-2026-0091".to_string()))
        );
        assert_eq!(
            range.get((1, 1)),
            Some(&Data::String(TURKISH_SAMPLE_TEXT.to_string()))
        );

        let summary = wb.worksheet_range("Özet").expect("summary range");
        assert_eq!(summary.get((0, 1)), Some(&Data::String("100".to_string())));
    }

    #[test]
    fn test_odt_sample() {
        let bytes = odt_sample(&[TURKISH_SAMPLE_TEXT]);
        let mut archive = ZipArchive::new(Cursor::new(bytes)).expect("open odt");
        {
            let first = archive.by_index(0).expect("first entry");
            assert_eq!(first.name(), "mimetype");
            assert_eq!(first.compression(), CompressionMethod::Stored);
        }
        let mut content = String::new();
        archive
            .by_name("content.xml")
            .expect("content.xml")
            .read_to_string(&mut content)
            .expect("read content.xml");
        assert!(content.contains("<text:p>"));
        assert!(content.contains(TURKISH_SAMPLE_TEXT));
    }

    #[test]
    fn test_rtf_sample_turkish() {
        let bytes = rtf_sample_turkish();
        let text = String::from_utf8(bytes).expect("utf8 rtf");
        assert!(text.starts_with(r"{\rtf1"));
        assert!(text.contains(r"\ansicpg1254"));
        assert!(text.contains(r"\u286?")); // Ğ
        assert!(text.contains(r"\u304?")); // İ
        assert!(text.contains(r"\u350?")); // Ş
    }

    #[test]
    fn test_msg_sample() {
        let payload = b"binary-attachment-payload";
        let bytes = msg_sample(
            TURKISH_SAMPLE_TEXT,
            "Ahmet Yılmaz",
            "ahmet@example.com",
            "Merhaba dünya",
            Some(("fatura.bin", payload)),
        );
        let mut comp = CompoundFile::open(Cursor::new(bytes)).expect("open cfb");

        let mut subj_raw = Vec::new();
        comp.open_stream("/__substg1.0_0037001F")
            .expect("subject stream")
            .read_to_end(&mut subj_raw)
            .expect("read subject");
        let subj_u16: Vec<u16> = subj_raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let decoded_subj = String::from_utf16(&subj_u16).expect("utf16");
        assert_eq!(decoded_subj, TURKISH_SAMPLE_TEXT);

        let mut att_raw = Vec::new();
        comp.open_stream("/__attach_version1.0_#00000000/__substg1.0_37010102")
            .expect("att stream")
            .read_to_end(&mut att_raw)
            .expect("read att");
        assert_eq!(att_raw, payload);
    }

    #[test]
    fn test_eml_multipart() {
        let att_bytes = b"inline-png-bytes";
        let eml = eml_multipart(
            "sender@example.com",
            "recipient@example.com",
            TURKISH_SAMPLE_TEXT,
            "Plain text body",
            Some("<p>HTML body <img src=\"cid:logo1\"/></p>"),
            Some("https://example.com/unsub?id=42"),
            &[
                EmlAttachment {
                    filename: "logo.png",
                    content_type: "image/png",
                    bytes: att_bytes,
                    content_id: Some("logo1"),
                },
                EmlAttachment {
                    filename: "doc.txt",
                    content_type: "text/plain",
                    bytes: b"hello doc",
                    content_id: None,
                },
            ],
        );
        let eml_str = String::from_utf8(eml).expect("ascii mime headers+base64");
        assert!(eml_str.contains("Content-Type: multipart/mixed;"));
        assert!(eml_str.contains("List-Unsubscribe: <https://example.com/unsub?id=42>"));
        assert!(eml_str.contains("Content-ID: <logo1>"));
        assert!(eml_str.contains("Subject: =?UTF-8?B?"));
        assert!(eml_str.contains(&BASE64_STANDARD.encode(att_bytes)));
    }

    #[test]
    fn test_zip_and_zip_slip() {
        let z = zip_archive(&[("a.txt", b"alpha"), ("nested/b.txt", b"beta")]);
        let mut archive = ZipArchive::new(Cursor::new(z)).expect("open zip");
        assert_eq!(archive.len(), 2);
        let mut b_content = String::new();
        archive
            .by_name("nested/b.txt")
            .expect("nested/b.txt")
            .read_to_string(&mut b_content)
            .expect("read");
        assert_eq!(b_content, "beta");

        let slip = zip_slip_archive(("safe.txt", b"ok"), b"pwned");
        let mut slip_arch = ZipArchive::new(Cursor::new(slip)).expect("open slip zip");
        assert_eq!(slip_arch.len(), 2);
        let entry = slip_arch.by_name("../../etc/passwd").expect("zip-slip entry preserved");
        assert_eq!(entry.name(), "../../etc/passwd");
    }
}
