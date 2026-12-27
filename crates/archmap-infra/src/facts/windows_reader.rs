//! Create the Windows reader in its job, including during an abrupt parent exit.
//! Creating a suspended process and assigning it afterwards leaves an orphan
//! if the host or a cancelled CLI exits between those two system calls.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, PipeReader},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    process::{Command, ExitStatus},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{JobObjects::*, Threading::*},
};

pub(super) struct EngineChild {
    job: OwnedHandle,
    process: OwnedHandle,
    diagnostic: Option<PipeReader>,
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl EngineChild {
    pub(super) fn stderr(&mut self) -> &mut Option<PipeReader> {
        &mut self.diagnostic
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let mut status = 0;
        // SAFETY: Both handles are owned for the duration of the queries.
        // The accounting buffer has the layout and size of the requested class.
        unsafe {
            match WaitForSingleObject(self.process.as_raw_handle(), 0) {
                WAIT_TIMEOUT => return Ok(None),
                WAIT_OBJECT_0 => {}
                _ => return Err(io::Error::last_os_error()),
            }
            check(QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            ))?;
            if info.ActiveProcesses != 0 {
                return Ok(None);
            }
            check(GetExitCodeProcess(
                self.process.as_raw_handle(),
                &mut status,
            ))?;
        }
        Ok(Some(ExitStatus::from_raw(status)))
    }

    pub(super) fn kill(&mut self) -> io::Result<()> {
        // SAFETY: This unnamed job belongs to this single reader invocation.
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

fn new_job() -> io::Result<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: Unnamed job with a non-inheritable handle. Take ownership
    // immediately so every error path closes it.
    unsafe {
        let handle = CreateJobObjectW(null(), null());
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(handle);
        check(SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ))?;
        Ok(job)
    }
}

fn inheritable(handle: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    let mut copy = null_mut();
    // SAFETY: Duplicate into our process, without changing the original.
    unsafe {
        let here = GetCurrentProcess();
        check(DuplicateHandle(
            here,
            handle.as_raw_handle(),
            here,
            &mut copy,
            0,
            TRUE,
            DUPLICATE_SAME_ACCESS,
        ))?;
        Ok(OwnedHandle::from_raw_handle(copy))
    }
}

fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut s: Vec<_> = text.encode_wide().collect();
    if s.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    s.push(0);
    Ok(s)
}

// Only the pinned reader's switches, operation names, and private relative
// request paths go here. No shell or user-supplied command lines.
fn command_line(command: &Command) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    for arg in std::iter::once(command.get_program()).chain(command.get_args()) {
        let mut word = wide(arg)?;
        word.pop();
        if word.contains(&u16::from(b'"')) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if !line.is_empty() {
            line.push(u16::from(b' '));
        }
        line.push(u16::from(b'"'));
        let trailing = word
            .iter()
            .rev()
            .take_while(|&&ch| ch == u16::from(b'\\'))
            .count();
        line.extend(word);
        line.extend(std::iter::repeat_n(u16::from(b'\\'), trailing));
        line.push(u16::from(b'"'));
    }
    line.push(0);
    Ok(line)
}

fn environment(command: &Command) -> io::Result<Vec<u16>> {
    let mut vars: Vec<_> = std::env::vars_os().collect();
    for (name, value) in command.get_envs() {
        vars.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
        if let Some(value) = value {
            vars.push((name.to_owned(), value.to_owned()));
        }
    }
    vars.sort_by_cached_key(|(name, _)| name.to_ascii_uppercase());
    let mut block = Vec::new();
    for (mut name, value) in vars {
        name.push("=");
        name.push(value);
        block.extend(wide(&name)?);
    }
    block.push(0);
    Ok(block)
}

pub(super) fn spawn_engine(command: Command, output: Option<File>) -> io::Result<Box<EngineChild>> {
    let program = wide(command.get_program())?;
    let mut line = command_line(&command)?;
    let cwd = command
        .get_current_dir()
        .map(|p| wide(p.as_os_str()))
        .transpose()?;
    let env = environment(&command)?;
    let job = new_job()?;
    let (stdout, stderr, diagnostic) = if let Some(file) = output {
        let (read, write) = io::pipe()?;
        (inheritable(&file)?, inheritable(&write)?, Some(read))
    } else {
        let sink = File::create("NUL")?;
        (inheritable(&sink)?, inheritable(&sink)?, None)
    };
    let handles = [inheritable(&File::open("NUL")?)?, stdout, stderr];
    let streams = handles.each_ref().map(AsRawHandle::as_raw_handle);
    let jobs = [job.as_raw_handle()];
    let mut start = STARTUPINFOEXW::default();
    start.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    start.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        start.StartupInfo.hStdInput,
        start.StartupInfo.hStdOutput,
        start.StartupInfo.hStdError,
    ] = streams;
    let mut child = PROCESS_INFORMATION::default();
    let mut bytes = 0;
    // SAFETY: The initial call queries the required size. The aligned storage,
    // job and stream arrays all outlive the initialized attribute list. Only
    // these three stream handles are inherited, never the kill-on-close job.
    unsafe {
        InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes);
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        start.lpAttributeList = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(
            start.lpAttributeList,
            2,
            0,
            &mut bytes,
        ))?;
        struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
        impl Drop for Attributes {
            fn drop(&mut self) {
                // SAFETY: Created only after initialization and dropped before storage.
                unsafe { DeleteProcThreadAttributeList(self.0) }
            }
        }
        let attributes = Attributes(start.lpAttributeList);
        for (key, values) in [
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs.as_slice()),
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, streams.as_slice()),
        ] {
            check(UpdateProcThreadAttribute(
                attributes.0,
                0,
                key as usize,
                values.as_ptr().cast(),
                size_of_val(values),
                null_mut(),
                null(),
            ))?;
        }
        check(CreateProcessW(
            program.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            TRUE,
            CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
            env.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |p| p.as_ptr()),
            &start.StartupInfo,
            &mut child,
        ))?;
        drop(OwnedHandle::from_raw_handle(child.hThread));
        Ok(Box::new(EngineChild {
            job,
            process: OwnedHandle::from_raw_handle(child.hProcess),
            diagnostic,
        }))
    }
}
