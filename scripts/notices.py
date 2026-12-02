"""Collect the locked Windows build's redistributable notices for the portable EXE."""
import json
from pathlib import Path
import subprocess
import zipfile
import urllib.request
import urllib.error
import concurrent.futures

def upstream(package, path):
    repo = (package["repository"] or "").removesuffix(".git")
    if not repo.startswith("https://github.com/") or not (path/".cargo_vcs_info.json").exists():
        return {}
    commit = json.loads((path/".cargo_vcs_info.json").read_text())["git"]["sha1"]
    owner_repo = "/".join(repo.split("/")[3:5])
    base = f"https://raw.githubusercontent.com/{owner_repo}/{commit}/"
    def get(name):
        try:
            with urllib.request.urlopen(base+name,timeout=15) as response:
                return name, response.read(1024*1024)
        except (OSError,urllib.error.URLError):
            return name,None
    with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
        return {n:b for n,b in pool.map(get,["LICENSE","LICENSE.md","LICENSE.txt","LICENSE-MIT","LICENSE-APACHE","LICENSE-ZLIB","COPYING","COPYING.md","UNLICENSE","NOTICE"]) if b}


root = Path(__file__).resolve().parents[1]
meta = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--format-version", "1",
    "--filter-platform", "x86_64-pc-windows-msvc",
], cwd=root))
entries = {}
index = []
for p in sorted(meta["packages"], key=lambda p: (p["name"], p["version"])):
    if not p["source"]:
        continue
    path = Path(p["manifest_path"]).parent
    label = f'{p["name"]}-{p["version"]}'
    index.append(f'{label}\t{p["license"]}\t{p["repository"] or ""}')
    for f in path.rglob("*"):
        if not f.is_file():
            continue
        name = f.name.lower()
        if name.startswith(("license", "licence", "copying", "notice", "copyright", "ofl.")) or "licenses" in [x.lower() for x in f.relative_to(path).parts[:-1]]:
            if f.stat().st_size <= 2**20:
                entries[label + "/" + f.relative_to(path).as_posix()] = f.read_bytes()
    if not any(k.startswith(label + "/") for k in entries):
        for n,b in upstream(p,path).items():
            entries[label+"/"+n]=b
        entries[label + "/METADATA.txt"] = (index[-1] + "\n" + "\n".join(p["authors"])).encode()
entries["DEPENDENCIES.tsv"] = ("Package\tLicense expression\tUpstream\n" + "\n".join(index) + "\n").encode()
entries["RSeekLite-LICENSE.txt"] = (root / "LICENSE").read_bytes()
entries["rdocs2md-LICENSE.txt"] = (root / "assets" / "rdocs2md-LICENSE").read_bytes()
target = root / "assets" / "third-party.zip"
with zipfile.ZipFile(target, "w", compression=zipfile.ZIP_DEFLATED) as out:
    for key, value in sorted(entries.items()):
        info = zipfile.ZipInfo(key)
        info.compress_type = zipfile.ZIP_DEFLATED
        out.writestr(info, value)
print(f"{len(index)} packages, {len(entries)} notices, {target.stat().st_size:,} bytes")

