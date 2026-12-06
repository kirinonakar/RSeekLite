"""Exercise MCP, startup state and native window decoration through the app's own diagnostics."""
import ctypes
import json
from pathlib import Path
import subprocess
import tempfile
import os
exe=Path("target/x86_64-pc-windows-msvc/release/RSeekLite.exe").resolve()

def check_settings_tabs(settings):
    assert [tab["tab"] for tab in settings["tabs"]]==list(range(4)),settings
    assert all(
        tab["content_fits"] and tab["footer_visible"] and tab["actions_aligned"]
        for tab in settings["tabs"]
    ),settings

with tempfile.TemporaryDirectory() as t:
    base=Path(t);root=base/"files";root.mkdir()
    (root/"report.md").write_text("quarterly revenue",encoding="utf8")
    env=dict(os.environ,RSEEKLITE_HOME=str(base/"profile"))
    subprocess.run([exe,"--reindex","--root",root],env=env,check=True,stdout=subprocess.DEVNULL)
    p=subprocess.Popen([exe,"--mcp"],env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,encoding="utf8")
    def request(i,method,params):
        p.stdin.write(json.dumps(dict(jsonrpc="2.0",id=i,method=method,params=params))+"\n");p.stdin.flush()
        r=json.loads(p.stdout.readline());assert r["id"]==i;return r["result"]
    def payload(r):return json.loads(r["content"][0]["text"])
    try:
        assert request(1,"initialize",{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}})["capabilities"]=={"tools":{}}
        p.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n');p.stdin.flush()
        assert len(request(2,"tools/list",{})["tools"])==3
        for i,(tool,arguments) in enumerate([("search_files",{"query":"report","limit":25}),("search_content",{"text":"quarterly revenue","types":"custom","extensions":"md"})],3):
            r=request(i,"tools/call",{"name":tool,"arguments":arguments})
            assert not r["isError"] and payload(r)["results"][0]["name"]=="report.md"
        r=request(5,"tools/call",{"name":"index_status","arguments":{}})
        assert payload(r)["records"]==2
    finally:p.stdin.close();p.wait(timeout=5)
    cfgpath=base/"profile/settings.json"
    cfg=json.loads(cfgpath.read_text(encoding="utf8"))
    for lang,theme in [("ko","dark"),("en","light"),("system","dark")]:
        cfg.update(language=lang,theme=theme);cfgpath.write_text(json.dumps(cfg),encoding="utf8")
        state=json.loads(subprocess.check_output([exe,"--benchmark-ui","settings"],env=env,timeout=15))
        check_settings_tabs(state)
        assert state["rows"]==0,state
        assert state["font_count"]>1 and state["font"],state
        assert not state["native_menu"] and state["dark_caption"]==(theme=="dark"),state
        assert (state["red"]<128)==(theme=="dark"),state
        if lang!="system":assert state["ko"]==(lang=="ko"),state
        print(lang,theme,state)

    cfg.update(font_family="Segoe UI",geometry=[20,20,600,380])
    cfgpath.write_text(json.dumps(cfg),encoding="utf8")
    settings=json.loads(subprocess.check_output([exe,"--benchmark-ui","settings"],env=env,timeout=15))
    check_settings_tabs(settings)
    assert settings["font"]=="Segoe UI",settings


    selection=json.loads(subprocess.check_output([exe,"--benchmark-ui","selection"],env=env,timeout=12))
    assert selection["rows"] and selection["first_press"]==0 and selection["after_update"]==0 and selection["generation"]>=2,selection
    print("Selection on first press, retained after index update",selection)
