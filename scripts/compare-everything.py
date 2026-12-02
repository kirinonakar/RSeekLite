"""Compare isolated folder-index instances. Provide voidtools Everything and ES executable paths."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

parser=argparse.ArgumentParser()
parser.add_argument("--everything",type=Path,required=True)
parser.add_argument("--es",type=Path,required=True)
parser.add_argument("--rseek",type=Path,default=Path("target/x86_64-pc-windows-msvc/release/RSeekLite.exe"))
args=parser.parse_args()
everything,es,rseek=map(lambda p:str(p.resolve()),(args.everything,args.es,args.rseek))
with tempfile.TemporaryDirectory(prefix="rseek-compare-") as temp:
    base=Path(temp);root=base/"files";root.mkdir()
    for d in range(16):
        directory=root/str(d);directory.mkdir()
        for i in range(64):(directory/f"report-{i}.txt").touch()
    instance="RSeekBench"+uuid.uuid4().hex[:12]
    ini=base/"bench.ini"
    ini.write_text("[Everything]\napp_data=0\nrun_as_admin=0\nauto_include_fixed_volumes=0\nauto_include_removable_volumes=0\nauto_include_fixed_refs_volumes=0\nauto_include_removable_refs_volumes=0\nindex_size=1\nindex_date_created=1\nindex_date_modified=1\nindex_attributes=1\nfolders="+str(root)+"\nfolder_monitor_changes=1\nshow_tray_icon=0\nallow_http_server=0\nallow_etp_server=0\n",encoding="utf8")
    p=subprocess.Popen([everything,"-instance",instance,"-config",ini,"-db",base/"bench.db","-startup"],cwd=base)
    try:
        for _ in range(25):
            out=subprocess.run([es,"-instance",instance,"-timeout","2000","-get-result-count","file:"],capture_output=True,timeout=6)
            if out.stdout.strip().replace(b",",b"")==b"1024":break
            time.sleep(.2)
        else:raise RuntimeError(f"Unmatched index scope, {out.stdout[:60]!r}, {out.stderr[:120]!r}")
        subprocess.run([rseek,"--reindex","--root",root,"--data-dir",base/"profile"],stdout=subprocess.DEVNULL,check=True)
        rows=[]
        for name,cmd in [("Everything",[es,"-instance",instance,"-sort","name","report-5"]),("RSeekLite",[rseek,"--search","report-5","--data-dir",base/"profile"])]:
            for n in range(5):
                start=time.perf_counter();out=subprocess.check_output(cmd);ms=(time.perf_counter()-start)*1000
                count=len(out.splitlines());assert count==176,(name,count)
                rows.append(dict(tool=name,run=n,cli_wall_ms=ms,returned_paths=count,files=1024))
        Path("benchmarks/everything.jsonl").write_text("".join(json.dumps(r)+"\n" for r in rows),encoding="utf8")
    finally:
        subprocess.run([everything,"-instance",instance,"-exit"],timeout=10)
        try:p.wait(timeout=10)
        except subprocess.TimeoutExpired:p.kill();p.wait()

