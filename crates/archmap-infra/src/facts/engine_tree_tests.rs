use super::*;
use std::{env, process::Stdio, sync::mpsc, thread};

const FIXTURE: &str = "facts::engine_tree_tests::process_fixture";

pub(super) fn fixture(dir: &Path) -> Command {
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.args(["--ignored", "--exact", FIXTURE])
        .env("ARCHMAP_ENGINE_TREE_FIXTURE", dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

#[test]
#[ignore = "subprocess fixture for the Windows engine job test"]
fn process_fixture() {
    let Some(dir) = env::var_os("ARCHMAP_ENGINE_TREE_FIXTURE").map(PathBuf::from) else {
        return;
    };
    if let Some(mode) = env::var_os("ARCHMAP_ENGINE_TREE_PARENT") {
        let mut command = fixture(&dir);
        command.env_remove("ARCHMAP_ENGINE_TREE_PARENT");
        if mode == "owner-exits" {
            use std::os::windows::io::AsHandle;
            let output = std::io::stdout().as_handle().try_clone_to_owned().unwrap();
            let _reader = spawn_engine(command, Some(output.into())).unwrap();
            // Skip destructors, just like a caller killed during shutdown.
            std::process::exit(0);
        }
        let mut child = command.spawn().unwrap();
        if mode == "exit-first" {
            std::process::exit(0);
        }
        child.wait().unwrap();
    } else {
        fs::write(dir.join("ready"), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if dir.join("resume").is_file() {
                fs::write(dir.join("survived"), b"").unwrap();
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn cancellation_and_timeout_reap_descendants_even_after_the_leader_exits() {
    for (cancel, mode) in [(true, "wait"), (false, "exit-first")] {
        let dir = tempfile::tempdir().unwrap();
        let mut command = fixture(dir.path());
        command.env("ARCHMAP_ENGINE_TREE_PARENT", mode);
        let (mut pipe, output) = std::io::pipe().unwrap();
        let output = fs::File::from(std::os::windows::io::OwnedHandle::from(output));
        let mut group = spawn_engine(command, Some(output)).unwrap();
        let (done, eof) = mpsc::channel();
        thread::spawn(move || {
            done.send(std::io::copy(&mut pipe, &mut std::io::sink()))
                .ok()
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.path().join("ready").exists() {
            assert!(Instant::now() < deadline, "grandchild did not start");
            thread::sleep(Duration::from_millis(5));
        }
        let result = wait_for_engine(
            group.as_mut(),
            &AtomicBool::new(cancel),
            Duration::from_millis(80),
        );
        fs::write(dir.path().join("resume"), b"").unwrap();
        assert_eq!(
            result.unwrap_err(),
            if cancel { "CANCELLED" } else { "TIMEOUT" }
        );
        eof.recv_timeout(Duration::from_secs(2))
            .expect("descendant kept its pipe open")
            .unwrap();
        assert!(
            !dir.path().join("survived").exists(),
            "descendant ran after engine shutdown"
        );
    }
}

#[test]
fn abrupt_owner_exit_does_not_leave_a_reader_holding_the_output_pipe() {
    use std::os::windows::process::CommandExt;
    let root = tempfile::tempdir().unwrap();
    for n in 0..12 {
        let dir = root.path().join(format!("reader 订单 {n}"));
        fs::create_dir(&dir).unwrap();
        let mut owner = fixture(&dir)
            .env("ARCHMAP_ENGINE_TREE_PARENT", "owner-exits")
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = owner.stdout.take().unwrap();
        let (done, eof) = mpsc::channel();
        thread::spawn(move || {
            done.send(std::io::copy(&mut pipe, &mut std::io::sink()))
                .ok()
        });
        assert!(owner.wait().unwrap().success());
        eof.recv_timeout(Duration::from_secs(3))
            .expect("reader inherited the pipe beyond the lifetime of its owner")
            .unwrap();
        assert!(!dir.join("survived").exists());
    }
}
