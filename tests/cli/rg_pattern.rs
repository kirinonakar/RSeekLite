use super::support::{cli, fixture, ok};
use std::fs;

#[test]
fn rg_fixed_strings_searches_literally() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    fs::write(root.join("literal.txt"), "a.b\naxb\nERROR 42\n").unwrap();
    ok(&home, &["--reindex"]);
    let hit = |args: &[&str]| {
        ok(&home, args)
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["name"] == "literal.txt")
            .cloned()
    };
    let regex = hit(&["--content", "a.b", "--rg", "--json"]).unwrap();
    assert_eq!(
        regex["matches"],
        json!([
            {"line_number":1,"text":"a.b","match_start":0,"match_end":3,"byte_offset":0},
            {"line_number":2,"text":"axb","match_start":0,"match_end":3,"byte_offset":4}
        ])
    );
    let fixed = hit(&["--content", "a.b", "--rg", "-F", "--json"]).unwrap();
    assert_eq!(
        fixed["matches"],
        json!([{"line_number":1,"text":"a.b","match_start":0,"match_end":3,"byte_offset":0}])
    );
    let long = hit(&["--content", "error 42", "--rg", "--fixed-strings", "--json"]).unwrap();
    assert_eq!(
        long["matches"],
        json!([{"line_number":3,"text":"ERROR 42","match_start":0,"match_end":8,"byte_offset":8}])
    );
    let miss = cli(
        &home,
        &["--content", "error 42", "--rg", "-F", "--case", "--json"],
    );
    assert_eq!(miss.status.code(), Some(1));
    assert_eq!(miss.stdout, b"[]\n");
    let bracket = cli(&home, &["--content", "[", "--rg", "-F", "--json"]);
    assert_eq!(bracket.status.code(), Some(1));
    assert_eq!(String::from_utf8(bracket.stdout).unwrap().trim(), "[]");
}

#[test]
fn rg_smart_case_uses_pattern_literals_and_the_last_case_flag() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/case.txt"),
        "fooA\nFooA\nFOOA\nfooa\nÄbc\näbc\n",
    )
    .unwrap();
    let lines = |args: &[&str]| {
        let hits = ok(&home, &[args, &["src", "--json"]].concat());
        hits[0]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["line_number"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", "."]);
        }
        assert_eq!(lines(&["Foo"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-s", "foo"]), [1, 4]);
        assert_eq!(lines(&["Foo", "--case-sensitive"]), [2]);
        assert_eq!(lines(&["-S", "Foo"]), [2]);
        assert_eq!(lines(&["foo", "--smart-case"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-s", "foo", "-S", "-F"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-S", "Foo", "-i"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-i", "Foo", "-s"]), [2]);
        assert_eq!(lines(&["äbc", "-F", "-S"]), [5, 6]);
        assert_eq!(lines(&["Äbc", "-S", "-F"]), [5]);
        assert_eq!(lines(&[r"foo\D", "-S"]), [1, 2, 3, 4]);
        assert_eq!(lines(&[r"foo\pL", "-S"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["foo[A-Z]", "-S"]), [1]);
        assert_eq!(lines(&[r"foo\x41", "-S"]), [1]);
    }
}

#[test]
fn rg_defaults_to_the_same_case_rules_as_content_search() {
    let (_temp, root, home) = fixture();
    fs::write(root.join("case.txt"), "Samsung\nsamsung\nSAMSUNG\n").unwrap();
    ok(&home, &["--reindex"]);
    let names = |args: &[&str]| {
        let mut names = ok(&home, args)
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let plain = names(&["--content", "samsung", "--json"]);
    assert_eq!(plain, ["case.txt"]);
    assert_eq!(names(&["--content", "samsung", "--rg", "--json"]), plain);
    let sensitive = ok(&home, &["--content", "samsung", "--rg", "--case", "--json"]);
    assert_eq!(sensitive[0]["matches"].as_array().unwrap().len(), 1);
}
