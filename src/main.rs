#![windows_subsystem="windows"]
mod config; mod index; mod ntfs; mod watcher; mod search; mod shell; mod tray; mod ui; mod benchmark;
slint::include_modules!();
use anyhow::{Result,ensure,bail,Context};
use std::{ffi::OsString,io::{self,Write},path::PathBuf,sync::Arc};
use windows_sys::Win32::{System::Console::*,UI::WindowsAndMessaging::*};
const HELP:&str="RSeekLite — Fast file search. Minimal memory. Powered by Rust.
RSeekLite [--tray | --ui] [--data-dir DIRECTORY]
RSeekLite --search QUERY [--limit N] [--json] [--case] [--word] [--regex] [--path] [--sort name|path|size|date] [--desc]
RSeekLite --reindex [--root PATH ...] | --indexer | --status | --quit
RSeekLite --service                  Elevated one-shot NTFS index helper
RSeekLite --benchmark [COUNT]        Synthetic disk-backed index, JSON Lines
RSeekLite --version";
fn run(mut args:Vec<OsString>)->Result<()>{
    // Set the portable data root before starting any threads.
    if let Some(i)=args.iter().position(|v|v=="--data-dir"){
        ensure!(i+1<args.len(),"Expected a data directory");let p=std::path::absolute(PathBuf::from(&args[i+1]))?;unsafe{std::env::set_var("RSEEKLITE_HOME",p);}args.drain(i..i+2);
    }
    let cmd=args.first().and_then(|a|a.to_str()).unwrap_or("");
    match cmd{
        "--service"=>{ntfs::restricted_helper()?;let c=config::Config::load()?;watcher::status("Indexing NTFS");let result=index::rebuild(&c,|n|watcher::status(&format!("Indexing {n}")));match &result{Ok(_)=>watcher::status("Ready"),Err(e)=>watcher::status(&format!("Error: {e:#}"))};result?;},
        ""|"--tray"|"--ui"=>{let c=config::Config::load()?;tray::run(cmd=="--ui" || (cmd.is_empty() && !c.start_hidden))?},
        "--ui-child"=>ui::run(None)?,
        "--benchmark-ui"=>ui::run(Some(args.get(1).context("Specify hide, recreate or exit")?.to_string_lossy().into_owned()))?,
        "--licenses"=>{let dest=args.get(1).context("Specify an output ZIP path")?;let mut f=std::fs::OpenOptions::new().create_new(true).write(true).open(dest)?;f.write_all(include_bytes!("../assets/third-party.zip"))?;},
        "--hide"=>{tray::signal("hide")?;},
        "--quit"=>{tray::signal("quit")?;},
        "--help"|"-h"=>println!("{HELP}"),"--version"=>println!("RSeekLite {}",env!("CARGO_PKG_VERSION")),
        "--benchmark"=>benchmark::run(args.get(1).map(|v|v.to_string_lossy().parse()).transpose()?.unwrap_or(100000))?,
        "--reindex"|"--indexer"=>{
            let mut c=config::Config::load()?;let mut roots=vec![];let mut rest=args[1..].iter();while let Some(k)=rest.next(){ensure!(k=="--root","Unknown indexing option");roots.push(std::path::absolute(rest.next().context("--root requires a directory")?)?);}
            if !roots.is_empty(){c.roots=roots;c.save()?;}
            let n=index::rebuild(&c,|_|{})?;watcher::status("Ready");if !args[1..].is_empty(){tray::signal("reload")?;}println!("{}",serde_json::json!({"indexed":n,"database":index::active(&c)?}));
        }
        "--status"=>{let c=config::Config::load()?;let db=index::reader(&c)?;let count:i64=db.query_row("SELECT count(*) FROM files",[],|r|r.get(0))?;println!("{}",serde_json::json!({"records":count,"version":index::VERSION,"database":index::active(&c)?,"roots":c.roots,"engine":std::fs::read_to_string(config::home()?.join("engine.txt")).unwrap_or_default()}));}
        "--search"=>{
            let q=args.get(1).context("Expected a search expression")?.to_string_lossy();let mut opt=search::Options::default();let mut limit=None;let mut json=false;let mut rest=args[2..].iter();
            while let Some(k)=rest.next(){match k.to_str().unwrap_or(""){"--limit"=>limit=Some(rest.next().context("Expected a limit")?.to_string_lossy().parse()?),"--json"=>json=true,"--case"=>opt.case=true,"--word"=>opt.word=true,"--regex"=>opt.regex=true,"--path"=>opt.path=true,"--desc"=>opt.desc=true,"--sort"=>opt.sort=rest.next().context("Expected a sort column")?.to_string_lossy().into_owned(),_=>bail!("Unknown search option: {k:?}")}}
            let c=config::Config::load()?;let db=index::reader(&c)?;db.execute_batch("BEGIN")?;let plan=search::plan(&db,&q,&opt,limit)?;let mut w=io::BufWriter::new(io::stdout().lock());let mut first=true;if json{w.write_all(b"[")?;}
            search::stream(&db,&plan,Arc::default(),|id|{let h=search::hit(&db,id)?;if json{if !first{w.write_all(b",")?;}first=false;use std::os::windows::ffi::OsStrExt;
                let mut obj=serde_json::json!({"id":h.id,"name":h.name,"path":h.path.to_string_lossy(),"directory":h.directory,"size":h.size,"modified":h.modified});
                if h.path.to_str().is_none(){obj["path_utf16"]=serde_json::json!(h.native.encode_wide().collect::<Vec<_>>());}serde_json::to_writer(&mut w,&obj)?;
            }else{writeln!(w,"{}",h.path.display())?}Ok(())})?;if json{w.write_all(b"]\n")?}w.flush()?;
        }
        _=>bail!("Unknown option. {HELP}")
    }Ok(())
}
fn main(){
    let args:Vec<_>=std::env::args_os().skip(1).collect();let gui=args.is_empty()||args.iter().any(|a|a=="--ui"||a=="--ui-child"||a=="--tray"||a=="--service");
    if !gui{unsafe{AttachConsole(ATTACH_PARENT_PROCESS);}}
    if let Err(e)=run(args){let msg=format!("{e:#}");if gui{unsafe{MessageBoxW(std::ptr::null_mut(),tray::wide(&msg).as_ptr(),tray::wide("RSeekLite").as_ptr(),MB_ICONERROR);}}else{eprintln!("{msg}");}std::process::exit(1);}
}

