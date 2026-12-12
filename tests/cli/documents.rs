use super::support::{cli, fixture, ok, text_pdf, write_docx};
use std::fs;

#[test]
fn searches_rtf_and_probes_unknown_extensions_without_searching_binaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let home = dir.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("plain.unusual"), "unique phrase").unwrap();
    fs::write(root.join("extensionless"), "another unique phrase").unwrap();
    let mut unicode = vec![0xff, 0xfe];
    unicode.extend("unique phrase".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(root.join("unicode.mystery"), unicode).unwrap();
    fs::write(root.join("fake.exe"), b"unique phrase").unwrap();
    fs::write(
        root.join("binary.unknown"),
        b"\x89PNG\r\n\x1a\nunique phrase",
    )
    .unwrap();
    fs::write(
        root.join("control.blob"),
        b"\x01\x02\x03\x04\x05unique phrase",
    )
    .unwrap();
    fs::write(root.join("office.rtf"), br"{\rtf1\ansi\ansicpg949{\info{\title hidden metadata}}unique \b phrase\b0\par \'c7\'d1\'b1\'db \u55357?\u56832?}").unwrap();
    ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
    let names = |query, types| {
        let result = ok(&home, &["--content", query, "--types", types, "--json"]);
        let mut names = result
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    assert_eq!(
        names("unique phrase", "text"),
        ["extensionless", "plain.unusual", "unicode.mystery"]
    );
    assert_eq!(
        names("unique phrase", "all"),
        [
            "extensionless",
            "office.rtf",
            "plain.unusual",
            "unicode.mystery"
        ]
    );
    assert_eq!(names("한글 😀", "office"), ["office.rtf"]);
    assert!(names("hidden metadata", "office").is_empty());
}
#[test]
fn searches_legacy_hwp_paragraphs_tables_and_captions() {
    use std::io::Write;

    fn units(out: &mut Vec<u8>, values: &[u16]) {
        out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    }

    fn paragraph(out: &mut Vec<u8>, shape_size: usize, chars: u16, styled: bool) {
        let mut header = [0; 12];
        header[0] = u8::from(!styled);
        header[1..3].copy_from_slice(&chars.to_le_bytes());
        header[3] = 1;
        header[5] = u8::from(styled);
        out.extend(header);
        out.resize(out.len() + shape_size, 0);
        if styled {
            out.extend([0; 187]);
        }
        out.extend([0; 14]);
        if styled {
            out.resize(out.len() + 1 + shape_size, 0);
            out.extend(std::iter::repeat_n(1, usize::from(chars) - 1));
        }
    }

    let (_temp, root, home) = fixture();
    let korean = [0xd065, 0x8b69, 32, 0x88f1, 0xac82, 13]; // 한글 검색 in HNC.
    let cell = [0xce61, 32, 0x1f02, 0x1f62, 0x4000, 13]; // 표 あア伽 in HNC.
    for (version, groups, compressed) in [("2.00", 5, false), ("2.10", 7, true), ("3.00", 7, true)]
    {
        let shape_size = 10 + 3 * groups;
        let mut body = vec![0; 2 + 40 + (groups - 1) * 2 + 2 + 20 + shape_size + 187];
        body[0] = 1;
        body[40 + groups * 2] = 1;
        paragraph(&mut body, shape_size, korean.len() as u16, true);
        units(&mut body, &korean);

        paragraph(&mut body, shape_size, 5, false);
        units(&mut body, &[10, 0, 0, 10]);
        let mut table = [0; 84 + 27];
        table[80] = 1;
        body.extend(table);
        paragraph(&mut body, shape_size, cell.len() as u16, true);
        units(&mut body, &cell);
        body.resize(body.len() + 12 + shape_size, 0);
        let caption: Vec<_> = "Table caption".encode_utf16().chain([13]).collect();
        paragraph(&mut body, shape_size, caption.len() as u16, false);
        units(&mut body, &caption);
        body.resize(body.len() + 12 + shape_size, 0);
        units(&mut body, &[13]);
        body.resize(body.len() + 12 + shape_size, 0);

        let mut file =
            format!("HWP Document File V{version} \x1a\x01\x02\x03\x04\x05").into_bytes();
        file.resize(30 + 128 + 1008 + 4, 0);
        file[30 + 124] = u8::from(compressed);
        file[30 + 126] = 4;
        if compressed {
            let mut encoder =
                flate2::write::DeflateEncoder::new(file, flate2::Compression::default());
            encoder.write_all(&body).unwrap();
            file = encoder.finish().unwrap();
            if version == "2.10" {
                let mut crc = flate2::Crc::new();
                crc.update(&body);
                file.extend(crc.sum().to_le_bytes());
                file.extend((body.len() as u32).to_le_bytes());
            }
        } else {
            file.extend(body);
            let mut protected = file.clone();
            protected[30 + 96] = 1;
            fs::write(root.join("protected.hwp"), protected).unwrap();
            let mut truncated = file.clone();
            truncated.truncate(30 + 128 + 1008 + 4 + 3);
            fs::write(root.join("truncated.hwp"), truncated).unwrap();
        }
        fs::write(root.join(format!("v{version}.HWP")), file).unwrap();
    }

    let mut modern = cfb::create(root.join("modern.hwp")).unwrap();
    let mut header = [0; 40];
    header[..17].copy_from_slice(b"HWP Document File");
    header[35] = 5;
    modern
        .create_stream("/FileHeader")
        .unwrap()
        .write_all(&header)
        .unwrap();
    modern.create_storage("/BodyText").unwrap();
    let text: Vec<_> = "한글 검색".encode_utf16().chain([13]).collect();
    let mut record = (67 | ((text.len() as u32 * 2) << 20))
        .to_le_bytes()
        .to_vec();
    units(&mut record, &text);
    modern
        .create_stream("/BodyText/Section0")
        .unwrap()
        .write_all(&record)
        .unwrap();
    modern.flush().unwrap();
    drop(modern);

    ok(&home, &["--reindex"]);
    let legacy = ["v2.00.HWP", "v2.10.HWP", "v3.00.HWP"];
    // The isolated parser rejects the protected and truncated fixtures.
    // Neither rejection should turn a successful search into an I/O error.
    for (term, code) in [("Table caption", 0), ("absent", 1)] {
        let result = cli(&home, &[term, "--ext", "hwp", "--diagnostics"]);
        assert_eq!(result.status.code(), Some(code), "{result:?}");
        let stats: serde_json::Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(stats["skipped_files"], 2);
    }
    for (term, filter, value, expected) in [
        (
            "한글 검색",
            "--types",
            "office",
            ["modern.hwp", legacy[0], legacy[1], legacy[2]].as_slice(),
        ),
        ("표 あア伽", "--ext", "hwp", legacy.as_slice()),
        ("Table caption", "--types", "all", legacy.as_slice()),
        ("검색표", "--types", "office", &[]),
    ] {
        let hits = ok(&home, &["--content", term, filter, value, "--json"]);
        let mut names: Vec<_> = hits
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, expected, "{term}");
    }
}

#[test]
fn searches_pdf_text_by_type_and_custom_extension() {
    use lopdf::{Stream, dictionary};

    let (_temp, root, home) = fixture();
    let mut pdf = text_pdf();
    pdf.save(root.join("document.PDF")).unwrap();
    ok(&home, &["--reindex"]);

    for (term, filter, value) in [
        ("quarterly revenue", "--types", "pdf"),
        ("한글", "--ext", "PDF;txt"),
    ] {
        let hits = ok(&home, &["--content", term, filter, value, "--json"]);
        assert_eq!(hits.as_array().unwrap().len(), 1, "{term}");
        assert_eq!(hits[0]["name"], "document.PDF");
    }
    let all = ok(&home, &["--content", "한글", "--types", "all", "--json"]);
    assert_eq!(all[0]["name"], "document.PDF");
    assert_eq!(ok(&home, &["--content", "한글", "--json"]), all);
    assert_eq!(
        ok(
            &home,
            &["--search", "ext:pdf", "--content", "한글", "--json"],
        ),
        all,
    );
    assert_eq!(
        ok(&home, &["--content", "한글", "--ext", "txt", "--json"]),
        serde_json::json!([]),
    );
    let cache = rusqlite::Connection::open(home.join("document-text-v1.db")).unwrap();
    assert_eq!(
        cache
            .query_row("SELECT count(*) FROM documents", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1,
    );
    let rg = &["--content", "^한글$", "--types", "pdf", "--rg", "--json"];
    for _ in 0..2 {
        let hits = ok(&home, rg);
        assert_eq!(
            hits[0]["matches"][0],
            serde_json::json!({"line_number":2,"page":1,"text":"한글","match_start":0,"match_end":6,"byte_offset":18})
        );
    }
    // The large-PDF worker uses the same line boundaries as the in-process parser.
    pdf.add_object(Stream::new(
        dictionary! { "Subtype" => "Image" },
        vec![0; 32 << 20],
    ));
    pdf.save(root.join("large.PDF")).unwrap();
    ok(&home, &["--reindex"]);
    let hits = ok(&home, rg);
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[1]["name"], "large.PDF");
    assert_eq!(hits[1]["matches"], hits[0]["matches"]);
    assert_eq!(
        ok(
            &home,
            &[
                "--content",
                "quarterly revenue",
                "--types",
                "text",
                "--json"
            ]
        ),
        serde_json::json!([])
    );
}

#[test]
fn rg_reports_pdf_page_numbers() {
    let (_temp, root, home) = fixture();
    let mut pdf = text_pdf();
    let first = *pdf.get_pages().values().next().unwrap();
    let (pages_id, contents) = {
        let page = pdf.get_object(first).unwrap().as_dict().unwrap();
        (
            page.get(b"Parent").unwrap().as_reference().unwrap(),
            page.get(b"Contents").unwrap().clone(),
        )
    };
    let second = pdf.add_object(lopdf::dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => contents
    });
    let pages = pdf.get_object_mut(pages_id).unwrap().as_dict_mut().unwrap();
    let mut kids = pages.get(b"Kids").unwrap().as_array().unwrap().clone();
    kids.push(second.into());
    pages.set("Kids", kids);
    pages.set("Count", 2i64);
    pdf.save(root.join("pages.PDF")).unwrap();
    ok(&home, &["--reindex"]);
    let hits = ok(
        &home,
        &["--content", "^한글$", "--types", "pdf", "--rg", "--json"],
    );
    let matches = hits[0]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["page"], 1);
    assert_eq!(matches[1]["page"], 2);
    let plain = cli(&home, &["--content", "^한글$", "--types", "pdf", "--rg"]);
    assert!(plain.status.success());
    assert_eq!(
        String::from_utf8(plain.stdout).unwrap(),
        format!(
            "{}\npage 1:한글\npage 2:한글\n",
            root.join("pages.PDF").display()
        )
    );
}

#[test]
fn content_search_reuses_document_cache_and_preserves_order() {
    let (_temp, root, home) = fixture();
    let doc = root.join("000.docx");
    write_docx(&doc, "Shared term");
    for i in 1..=20 {
        fs::write(root.join(format!("{i:03}.txt")), "Shared term").unwrap();
    }
    ok(&home, &["--reindex"]);
    let search = |term| ok(&home, &["--content", term, "--json"]);
    let hits = search("Shared term");
    assert_eq!(hits.as_array().unwrap().len(), 21);
    assert_eq!(hits[0]["name"], "000.docx");
    assert_eq!(hits[20]["name"], "020.txt");
    assert_eq!(
        ok(
            &home,
            &[
                "--content",
                "Shared term",
                "--types",
                "all",
                "--desc",
                "--limit",
                "2",
                "--json"
            ]
        ),
        serde_json::json!([hits[20], hits[19]]),
    );

    let cache = rusqlite::Connection::open(home.join("document-text-v1.db")).unwrap();
    let version = || {
        cache
            .pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let cached = version();
    assert_eq!(search("Later paragraph")[0]["name"], "000.docx");
    assert_eq!(search("termLater"), serde_json::json!([]));
    assert_eq!(version(), cached);

    let before = fs::metadata(&doc).unwrap();
    write_docx(&doc, "Edited term");
    let file = fs::File::options().write(true).open(&doc).unwrap();
    assert_eq!(file.metadata().unwrap().len(), before.len());
    file.set_modified(before.modified().unwrap()).unwrap();
    drop(file);
    assert_eq!(search("Edited term")[0]["name"], "000.docx");
    assert_eq!(search("Shared term").as_array().unwrap().len(), 20);
    assert_ne!(version(), cached);

    let settings = home.join("settings.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    config["document_cache_mib"] = 0.into();
    fs::write(settings, serde_json::to_vec(&config).unwrap()).unwrap();
    write_docx(&doc, "Uncached term");
    let before = version();
    assert_eq!(search("Uncached term")[0]["name"], "000.docx");
    assert_eq!(version(), before);
}
