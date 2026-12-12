use super::support::{CLI_EXE, cli_in, fixture, ok};
use std::{fs, path::Path, process::Command};

#[test]
fn cloud_content_needs_a_folder_or_keyword_and_skips_offline_files() {
    use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};

    let (_temp, root, home) = fixture();
    let cloud = root.join("Cloud");
    fs::create_dir(&cloud).unwrap();
    fs::write(root.join("local.txt"), "cloud fixture phrase").unwrap();
    fs::write(cloud.join("report.txt"), "cloud fixture phrase").unwrap();
    let offline = cloud.join("remote.txt");
    fs::write(&offline, "cloud fixture phrase").unwrap();
    let stale = root.join("stale-local.txt");
    fs::write(&stale, "cloud fixture phrase").unwrap();
    let make_offline = |path: &Path| {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        assert_ne!(
            unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_OFFLINE) },
            0
        );
    };
    make_offline(&offline);
    ok(&home, &["--reindex"]);
    make_offline(&stale);
    let names = |args: &[&str]| {
        let output = Command::new(CLI_EXE)
            .current_dir(&root)
            .env("OneDrive", &cloud)
            .args(args)
            .args(["--json", "--data-dir"])
            .arg(&home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        hits.into_iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&["--content", "cloud fixture phrase"]), ["local.txt"]);
    assert_eq!(
        names(&[
            "--content",
            "cloud fixture phrase",
            "--folder",
            root.to_str().unwrap()
        ]),
        ["local.txt", "report.txt"]
    );
    assert_eq!(
        names(&[
            "--content",
            "cloud fixture phrase",
            "--folder",
            cloud.to_str().unwrap()
        ]),
        ["report.txt"]
    );
    for query in ["content:\"cloud fixture phrase\" report", "report"] {
        assert_eq!(
            names(&["--search", query, "--content", "cloud fixture phrase"]),
            ["report.txt"]
        );
    }
    assert_eq!(
        names(&["--search", "content:\"cloud fixture phrase\" report"]),
        ["report.txt"]
    );
    assert_eq!(
        names(&[
            "--search",
            "report OR ext:txt",
            "--content",
            "cloud fixture phrase"
        ]),
        ["local.txt"]
    );
    assert_ne!(
        fs::symlink_metadata(offline).unwrap().file_attributes() & FILE_ATTRIBUTE_OFFLINE,
        0
    );
}

#[test]
fn content_search_defaults_to_the_current_directory() {
    let (_temp, root, home) = fixture();
    let nested = root.join("Projects");
    fs::write(root.join("top.txt"), "scoped phrase").unwrap();
    fs::write(nested.join("deep.txt"), "scoped phrase").unwrap();
    ok(&home, &["--reindex"]);
    let names = |dir: &Path, args: &[&str]| {
        let output = cli_in(dir, &home, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut names = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            .unwrap()
            .into_iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let content = ["--content", "scoped phrase", "--json"];
    assert_eq!(names(&nested, &content), ["deep.txt"]);
    assert_eq!(names(&root, &content), ["deep.txt", "top.txt"]);
    let mut widened = content.to_vec();
    widened.extend(["--folder", root.to_str().unwrap()]);
    assert_eq!(names(&nested, &widened), ["deep.txt", "top.txt"]);
    let mut whole = content.to_vec();
    whole.push("--global");
    assert_eq!(names(&nested, &whole), ["deep.txt", "top.txt"]);
    let mut conflict = whole.clone();
    conflict.extend(["--folder", root.to_str().unwrap()]);
    assert!(!cli_in(&nested, &home, &conflict).status.success());
}

#[test]
fn searches_cp949_after_ascii_across_read_boundaries() {
    let (_temp, root, home) = fixture();
    let korean = "한글 인코딩 문서 검색입니다. 뷁";
    let (cp949, _, errors) = encoding_rs::EUC_KR.encode(korean);
    assert!(!errors);
    for (offset, ext, encoded) in [
        (60_000, "txt", cp949.as_ref()),
        (65_535, "txt", cp949.as_ref()),
        (65_536, "txt", cp949.as_ref()),
        (131_071, "unknown", cp949.as_ref()),
        (196_608, "txt", cp949.as_ref()),
        (131_071, "log", korean.as_bytes()),
    ] {
        let prefix = b"start\n";
        let label = b"marker ";
        let mut bytes = prefix.to_vec();
        bytes.resize(offset - label.len() - 1, b'x');
        bytes.push(b'\n');
        bytes.extend_from_slice(label);
        bytes.extend_from_slice(encoded);
        bytes.extend_from_slice(b"\r\nend\n");
        fs::write(root.join(format!("{offset}.{ext}")), bytes).unwrap();
    }
    let dense_line = [cp949.as_ref(), b"\n"].concat();
    let path = root.join("dense.txt");
    fs::write(&path, dense_line.repeat(3500)).unwrap();
    ok(&home, &["--reindex"]);

    let dense = ok(&home, &["--content", korean, "--ext", "txt", "--json"]);
    assert!(
        dense
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["name"] == "dense.txt")
    );
    let needle = format!("marker {korean}");
    let files = ok(&home, &["--content", &needle, "--json"]);
    assert_eq!(files.as_array().unwrap().len(), 6);
    let files = ok(&home, &["--content", &needle, "--rg", "--json"]);
    let files = files.as_array().unwrap();
    assert_eq!(files.len(), 6);
    for file in files {
        assert_eq!(file["matches"][0]["line_number"], 3);
        assert_eq!(file["matches"][0]["text"], needle);
    }
}

#[test]
fn searches_chinese_legacy_encodings_and_windows_shift_jis() {
    use encoding_rs::{BIG5, GB18030, GBK, SHIFT_JIS};

    let (_temp, root, home) = fixture();
    let cases = [
        (
            "big5.txt",
            BIG5,
            "天空飄著白雲，海風從遠方送來潮水的聲音。",
            0,
        ),
        ("gbk.txt", GBK, "明天下午请把这份报告交给学校的老师。", 0),
        ("gb18030.txt", GB18030, "𠀀😀", 65_535),
        (
            "shift-jis.txt",
            SHIFT_JIS,
            "日本語のテキストです。今日は漢1ｶ2を検索します。",
            0,
        ),
    ];
    for (file, encoding, text, offset) in cases {
        let (encoded, _, errors) = encoding.encode(text);
        assert!(!errors);
        let mut bytes = vec![b'\n'; offset];
        bytes.extend_from_slice(&encoded);
        fs::write(root.join(file), bytes).unwrap();
    }
    fs::write(
        root.join("cp932.html"),
        b"<meta charset=windows-31j>\n\xa0\xfd\xfe\xff\x82",
    )
    .unwrap();
    ok(&home, &["--reindex"]);

    for (file, text) in cases
        .into_iter()
        .map(|(file, _, text, _)| (file, text))
        .chain([("cp932.html", "\u{f8f0}\u{f8f1}\u{f8f2}\u{f8f3}\u{fffd}")])
    {
        let hits = ok(&home, &["--content", text, "--rg", "-F", "--json"]);
        assert_eq!(hits.as_array().unwrap().len(), 1, "{file}: {hits}");
        assert_eq!(hits[0]["name"], file);
        assert_eq!(hits[0]["matches"][0]["text"], text);
    }
}

#[test]
fn content_previews_split_cr_lf_and_crlf_at_read_boundaries() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    let chinese = "搜索第一行\r其他内容\r搜索第三行\r搜索第四行\r";
    let (encoded, _, errors) = encoding_rs::GBK.encode(chinese);
    assert!(!errors);
    fs::write(root.join("cr.txt"), encoded).unwrap();

    let mut mixed = vec![b'x'; 65_535];
    mixed.extend_from_slice("\r\n搜索第二行\r\r\n搜索第四行\n搜索第五行".as_bytes());
    fs::write(root.join("mixed.txt"), mixed).unwrap();
    ok(&home, &["--reindex"]);

    let hits = ok(&home, &["--content", "^搜索.*$", "--rg", "--json"]);
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 2);
    for (file, matches) in [
        (
            "cr.txt",
            json!([
                {"line_number": 1, "text": "搜索第一行","match_start":0,"match_end":15,"byte_offset":0},
                {"line_number": 3, "text": "搜索第三行","match_start":0,"match_end":15,"byte_offset":29},
                {"line_number": 4, "text": "搜索第四行","match_start":0,"match_end":15,"byte_offset":45},
            ]),
        ),
        (
            "mixed.txt",
            json!([
                {"line_number": 2, "text": "搜索第二行","match_start":0,"match_end":15,"byte_offset":65537},
                {"line_number": 4, "text": "搜索第四行","match_start":0,"match_end":15,"byte_offset":65555},
                {"line_number": 5, "text": "搜索第五行","match_start":0,"match_end":15,"byte_offset":65571},
            ]),
        ),
    ] {
        let hit = hits.iter().find(|hit| hit["name"] == file).unwrap();
        assert_eq!(hit["matches"], matches, "{file}");
    }
}
