"""Check the CLI end to end against generated encoded text and Office documents."""
import codecs
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from zipfile import ZipFile

exe = Path(sys.argv[1] if len(sys.argv)>1 else "target/x86_64-pc-windows-msvc/release/RSeekLite.exe").resolve()
with tempfile.TemporaryDirectory() as t:
    base=Path(t); root=base/"files"; root.mkdir()
    def run(*args):
        result = subprocess.run([exe, *args, "--data-dir", base/"state"], cwd=root, capture_output=True)
        if args[0] == "--content" and result.returncode == 1:
            assert json.loads(result.stdout) == []
        else:
            result.check_returncode()
        return result.stdout
    examples=[
        ("utf-8","한글 검색 본문","txt"),("utf-8-sig","한글 검색 본문","txt"),
        ("utf-16","한글 검색 본문","md"),("utf-32","한글 검색 본문","log"),
        ("cp949","인코딩 자동 감지 문서 검색입니다","toml"),("johab","인코딩 자동 감지 문서 검색입니다","log"),
        ("shift_jis","日本語のファイルを検索します","txt"),("iso2022_jp","日本語のファイルを検索します","txt"),
        ("gb18030","中文文件内容搜索𠀀","json"),("big5","繁體中文文件內容搜尋","txt")]
    for enc,body,ext in examples:
        (root/f"{enc}.{ext}").write_bytes(body.encode(enc))
    (root/"custom.xyz").write_text("custom-only marker",encoding="utf8")
    (root/"boundary.txt").write_bytes(b"x"*65530+b"interblock-needle")
    (root/"bad.docx").write_bytes(b"not a zip")
    for ext,parts in {
        "docx":{"word/document.xml":'<w:document xmlns:w="w"><w:p><w:r><w:t>Office</w:t></w:r><w:r><w:t> needle</w:t></w:r></w:p></w:document>'},
        "xlsx":{"xl/workbook.xml":'<w xmlns:r="r"><sheet r:id="s"/></w>',"xl/_rels/workbook.xml.rels":'<Relationships><Relationship Id="s" Target="worksheets/sheet1.xml"/></Relationships>',"xl/sharedStrings.xml":'<sst><si><t>Office needle</t></si><si><t>unused marker</t></si></sst>',"xl/worksheets/sheet1.xml":'<w><c t="s"><v>0</v></c></w>'},
        "pptx":{"ppt/presentation.xml":'<p xmlns:r="r"><sldId r:id="s"/></p>',"ppt/_rels/presentation.xml.rels":'<Relationships><Relationship Id="s" Target="slides/slide1.xml"/></Relationships>',"ppt/slides/slide1.xml":'<s><p><t>Office needle</t></p></s>'},
        "hwpx":{"Contents/section0.xml":'<s><p><t>Office needle</t></p></s>'}}.items():
        with ZipFile(root/f"example.{ext}","w") as z:
            for name,text in parts.items():z.writestr(name,text)
    run("--reindex","--root",root)
    def names(*args):return {x["name"] for x in json.loads(run(*args,"--json"))}
    for enc,body,ext in examples:
        assert f"{enc}.{ext}" in names("--content",body,"--types","text"),enc
    assert names("--content","interblock-needle")=={"boundary.txt"}
    assert names("--content","custom-only","--ext","*.xyz")=={"custom.xyz"}
    assert names("--content","Office needle","--types","office")=={f"example.{e}" for e in ("docx","xlsx","pptx","hwpx")}
    assert not names("--content","unused marker","--types","office")
    print("Validated 10 text encodings, cross-block matching, custom extensions, four Office formats, and malformed-document isolation.")

