use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{env, fs, io::Write, path::{Path,PathBuf}};

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Config {
    #[serde(skip)] pub internal_exclude:Vec<PathBuf>,
    pub roots: Vec<PathBuf>, pub exclude: Vec<PathBuf>, pub index_dir: Option<PathBuf>,
    pub language: String, pub theme: String, pub renderer:String, pub mode: String,
    pub hotkey: String, pub autostart: bool, pub start_hidden: bool, pub close_to_tray: bool,
    pub escape_to_tray: bool, pub topmost:bool, pub trigram:bool,
    pub sizes:bool, pub modified:bool, pub attributes:bool, pub cache_mib:u32,
    pub icon_cache:usize, pub threads:u32, pub retain_seconds:u32, pub release_maps:bool, pub checkpoint_pages:u32,
    pub history:Vec<String>, pub filters:Vec<String>, pub widths:[i32;4], pub columns:[bool;4],
    pub sort:String, pub descending:bool, pub geometry:Option<[i32;4]>,
}
impl Default for Config {
    fn default()->Self{
        let home=PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default());
        let mut roots:Vec<_>=["Desktop","Documents","Downloads"].iter().map(|p|home.join(p)).filter(|p|p.is_dir()).collect();
        if roots.is_empty() {roots.push(home);}
        Self{roots,internal_exclude:vec![],exclude:vec![],index_dir:None,language:"system".into(),theme:"system".into(),renderer:"software".into(),
            mode:"balanced".into(),hotkey:"Ctrl+Alt+Space".into(),autostart:false,start_hidden:false,close_to_tray:true,
            escape_to_tray:true,topmost:false,trigram:true,sizes:true,modified:true,attributes:true,cache_mib:8,
            icon_cache:128,threads:1,retain_seconds:0,release_maps:true,checkpoint_pages:1000,history:vec![],filters:vec![],widths:[260,420,96,146],columns:[true;4],sort:"name".into(),descending:false,geometry:None}
    }
}
pub fn windows_korean()->bool{
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages,GetUserDefaultUILanguage,MUI_LANGUAGE_NAME};
    let mut count=0;let mut size=0;
    // The first entry is the current user's most preferred display language; the buffer is a MULTI_SZ.
    unsafe{
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME,&mut count,std::ptr::null_mut(),&mut size)!=0 && size>1{
            let mut buf=vec![0u16;size as usize];
            if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME,&mut count,buf.as_mut_ptr(),&mut size)!=0{
                let end=buf.iter().position(|&c|c==0).unwrap_or(buf.len());
                return String::from_utf16_lossy(&buf[..end]).split('-').next().is_some_and(|s|s.eq_ignore_ascii_case("ko"));
            }
        }
        GetUserDefaultUILanguage() & 0x03ff == 0x12
    }
}
pub fn korean(setting:&str,system_korean:bool)->bool{match setting{"ko"=>true,"en"=>false,_=>system_korean}}
pub fn home()->Result<PathBuf>{
    let path=env::var_os("RSEEKLITE_HOME").map(PathBuf::from).or_else(||env::var_os("LOCALAPPDATA").map(|v|PathBuf::from(v).join("RSeekLite"))).context("LocalAppData is unavailable")?;
    Ok(std::path::absolute(path)?)
}
impl Config{
    pub fn load()->Result<Self>{
        let mut config:Self=match fs::read(home()?.join("settings.json")){
            Ok(b)=>serde_json::from_slice(&b).context("Invalid settings.json")?,
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Self::default(),Err(e)=>return Err(e.into())
        };config.internal_exclude=vec![home()?,config.store()?]; Ok(config)
    }
    pub fn save(&self)->Result<()>{
        let home=home()?; fs::create_dir_all(&home)?;
        atomic_write(&home.join("settings.json"),&serde_json::to_vec_pretty(self)?)
    }
    pub fn store(&self)->Result<PathBuf>{
        let p=self.index_dir.clone().unwrap_or(home()?.join("index"));
        ensure!(p.is_absolute(),"Index path must be absolute"); Ok(p)
    }
    pub fn cache(&self)->u32{match self.mode.as_str(){"low"=>2,"fast"=>64,_=>self.cache_mib.clamp(1,256)}}
}
pub fn atomic_write(path:&Path, bytes:&[u8])->Result<()>{
    let mut tmp=tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
    tmp.write_all(bytes)?;tmp.as_file().sync_all()?;tmp.persist(path)?;Ok(())
}

