use std::{
    env,
    fs::OpenOptions,
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::ExitCode,
};

fn main() -> ExitCode {
    let Some(address) = env::args().nth(1) else {
        return ExitCode::FAILURE;
    };
    if address == "--search-output" {
        let count = env::args()
            .nth(2)
            .unwrap()
            .parse::<usize>()
            .unwrap()
            .min(65_536);
        std::io::stdout().write_all(&vec![b'x'; count]).unwrap();
        return ExitCode::SUCCESS;
    }
    if address == "--search-descendant" {
        let marker = env::args().nth(2).unwrap();
        let mut child = std::process::Command::new(env::current_exe().unwrap())
            .args(["--search-wait", &marker])
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !std::path::Path::new(&marker).exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if env::args().nth(3).as_deref() == Some("wait") {
            child.wait().unwrap();
        } else {
            std::thread::spawn(move || child.wait().unwrap());
        }
        return ExitCode::SUCCESS;
    }
    if address == "--search-wait" {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        std::fs::write(
            env::args().nth(2).unwrap(),
            listener.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(10));
        return ExitCode::SUCCESS;
    }
    let Ok(listener) = TcpListener::bind(address) else {
        return ExitCode::FAILURE;
    };
    let Ok(response) = response_for_mode(env::args().nth(2).as_deref()) else {
        return ExitCode::FAILURE;
    };
    for stream in listener.incoming().take(32) {
        let Ok(mut stream) = stream else {
            return ExitCode::FAILURE;
        };
        let mut request = [0_u8; 16_384];
        if stream.read(&mut request).is_err() {
            return ExitCode::FAILURE;
        }
        if stream.write_all(response).is_err() {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn response_for_mode(mode: Option<&str>) -> Result<&'static [u8], ()> {
    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
    const FAILURE: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";

    if mode != Some("alternate") {
        return Ok(FAILURE);
    }
    let marker = alternate_marker()?;
    match OpenOptions::new().write(true).create_new(true).open(marker) {
        Ok(_) => Ok(FAILURE),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(OK),
        Err(_) => Err(()),
    }
}

fn alternate_marker() -> Result<PathBuf, ()> {
    let executable = env::current_exe().map_err(|_| ())?;
    let name = executable.file_name().ok_or(())?.to_str().ok_or(())?;
    Ok(executable.with_file_name(format!("{name}.alternate")))
}
