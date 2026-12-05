use std::{
    env, io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::{self, Command, ExitStatus, Stdio},
    ptr,
};
use windows_sys::Win32::System::{
    JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    },
    Threading::GetCurrentProcess,
};

fn supervise_children() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // Join before spawning so Windows assigns the child to the job at creation.
    unsafe {
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(job)
}

fn run() -> io::Result<ExitStatus> {
    let executable = env::current_exe()?.with_file_name("RSeekLite.exe");
    let args = env::args_os().skip(1);
    let mut command = Command::new(executable);
    if args.len() == 0 {
        command.arg("--help");
    }
    command
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
}

fn main() {
    // Some hosts restrict nested jobs. In that case still wait and forward stdio.
    let _job = supervise_children().ok();
    let code = match run() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("Could not run RSeekLite.exe next to RSeekLite-cli.exe: {error}");
            1
        }
    };
    // Windows closes the job handle during exit, after this process has its exit code.
    process::exit(code);
}
