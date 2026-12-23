/// Start a server command that was given `--port 0` and return the port in
/// the address it prints. Choosing a free port first lets another program take
/// it before the server does, and the test would talk to that one.
fn spawn_server(command: &mut std::process::Command) -> (std::process::Child, u16) {
    use std::io::BufRead;
    let mut child = command
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn the server");
    let out = std::io::BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    // Read on to the end, or a full pipe would stop the server.
    std::thread::spawn(move || {
        for line in out.lines().map_while(Result::ok) {
            let port = line.split("http://").nth(1).and_then(|address| {
                let after = address.split_once(':')?.1;
                after.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
            });
            if let Some(port) = port {
                let _ = tx.send(port);
            }
        }
    });
    match rx.recv_timeout(std::time::Duration::from_secs(60)) {
        Ok(port) => (child, port),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the server did not start: {e}");
        }
    }
}
