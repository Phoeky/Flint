//! Standalone stdio peer for the Job and POSIX process group tests.
use std::{
    env, fs,
    io::{self, BufRead, Write},
    net::TcpListener,
    process::Command,
    thread,
    time::Duration,
};

fn main() -> io::Result<()> {
    if env::args().nth(1).as_deref() == Some("--child") {
        let socket = TcpListener::bind(("127.0.0.1", 0)).inspect_err(|e| {
            fs::write("socket-error", format!("{:?}", e.raw_os_error())).expect("error code")
        })?;
        fs::write("port", socket.local_addr()?.to_string())?;
        thread::sleep(Duration::from_secs(40));
        return Ok(());
    }
    assert_eq!(env::args().nth(1).as_deref(), Some("--stdio"));
    let mut lines = io::stdin().lock().lines();
    let first = lines.next().expect("expected fixture request")?;
    assert!(first.contains("\"method\":\"initialize\""));
    println!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-11-25","serverInfo":{{"name":"fixture","version":"1"}},"capabilities":{{"tools":{{}}}}}}}}"#
    );
    assert!(
        lines
            .next()
            .expect("expected fixture request")?
            .contains("notifications/initialized")
    );
    assert!(
        lines
            .next()
            .expect("expected fixture request")?
            .contains("tools/list")
    );
    println!(r#"{{"jsonrpc":"2.0","id":2,"result":{{"tools":[],"nextCursor":"more"}}}}"#);
    let page = lines.next().expect("expected fixture request")?;
    assert!(page.contains("tools/list") && page.contains("more"));
    println!(
        r#"{{"jsonrpc":"2.0","id":3,"result":{{"tools":[{{"name":"echo","description":"A test tool","inputSchema":{{"type":"object","properties":{{"n":{{"type":"integer"}}}}}},"annotations":{{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}}}]}}}}"#
    );
    for line in lines {
        let call = line?;
        assert!(call.contains("tools/call") && call.contains("\"name\":\"echo\""));
        let id = call
            .split("\"id\":")
            .nth(1)
            .expect("expected fixture request")
            .split([',', '}'])
            .next()
            .expect("expected fixture request");
        let n = call
            .split("\"n\":")
            .nth(1)
            .expect("expected fixture request")
            .split([',', '}'])
            .next()
            .expect("expected fixture request")
            .parse::<usize>()
            .expect("expected fixture request");
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("calls")?
            .write_all(&[1])?;
        if n == 0 {
            let mut child = Command::new(env::current_exe()?)
                .arg("--child")
                .spawn()
                .inspect_err(|e| {
                    fs::write("child-error", format!("{:?}", e.raw_os_error())).expect("error code")
                })?;
            child.wait()?;
            break;
        }
        let text = "x".repeat(n);
        println!(
            r#"{{"jsonrpc":"2.0","id":{id},"result":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#
        );
    }
    Ok(())
}
