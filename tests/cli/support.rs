use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

pub(super) const CLI_EXE: &str = env!("CARGO_BIN_EXE_rsl");
pub(super) const MCP_INITIALIZE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    "\n"
);

pub(super) fn cli_in(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(CLI_EXE)
        .current_dir(dir)
        .args(args)
        .arg("--data-dir")
        .arg(home)
        .output()
        .unwrap()
}

pub(super) fn cli(home: &Path, args: &[&str]) -> Output {
    // Content searches default to the current directory, so run inside the fixture root.
    let root = home.parent().map(|dir| dir.join("files"));
    cli_in(
        root.as_deref()
            .filter(|root| root.is_dir())
            .unwrap_or(Path::new(".")),
        home,
        args,
    )
}

pub(super) fn ok(home: &Path, args: &[&str]) -> serde_json::Value {
    let o = cli(home, args);
    let result: serde_json::Value = serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|error| panic!("{args:?}: {error}, {o:?}"));
    let empty_search = result.as_array().is_some_and(Vec::is_empty);
    assert_eq!(
        o.status.code(),
        Some(i32::from(empty_search)),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    result
}

pub(super) fn fixture() -> (TempDir, PathBuf, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("files");
    let home = t.path().join("data");
    fs::create_dir_all(root.join("Projects")).unwrap();
    fs::write(root.join("Projects").join("보고서 Report.PDF"), b"123456").unwrap();
    fs::write(root.join("notes.txt"), b"abc").unwrap();
    ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
    (t, root, home)
}

pub(super) fn text_pdf() -> lopdf::Document {
    use lopdf::{Dictionary, Document, Object, Stream, dictionary};

    let mut pdf = Document::with_version("1.5");
    let pages = pdf.new_object_id();
    let latin = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding"
    });
    let cmap = pdf.add_object(Stream::new(
        Dictionary::new(),
        br#"
/CIDInit /ProcSet findresource begin 12 dict begin begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Test def /CMapType 2 def
1 begincodespacerange <0000> <FFFF> endcodespacerange
2 beginbfchar <0001> <D55C> <0002> <AE00> endbfchar
endcmap CMapName currentdict /CMap defineresource pop end end
"#
        .to_vec(),
    ));
    let hangul = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Hangul", "Encoding" => "Identity-H", "ToUnicode" => cmap
    });
    let resources = dictionary! { "Font" => dictionary! { "L" => latin, "K" => hangul } };
    let content = pdf.add_object(Stream::new(
        Dictionary::new(),
        b"BT /L 12 Tf [(Quarterly) -220 (revenue)] TJ /K 12 Tf 0 -15 Td <0001> Tj <0002> Tj ET"
            .to_vec(),
    ));
    let page =
        pdf.add_object(dictionary! { "Type" => "Page", "Parent" => pages, "Contents" => content });
    pdf.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()], "Resources" => resources
        }),
    );
    let catalog = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    pdf.trailer.set("Root", catalog);
    pdf.compress();
    pdf
}

pub(super) fn write_docx(path: &Path, term: &str) {
    use std::io::Write;

    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    zip.start_file(
        "word/document.xml",
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )
    .unwrap();
    write!(
        zip,
        "<document><p><t>{term}</t></p><p><t>Later paragraph</t></p></document>"
    )
    .unwrap();
    zip.finish().unwrap();
}
