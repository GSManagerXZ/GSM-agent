//! 独立 Linux Docker 验收镜像入口。终端使用原 PTY 探针，端口提供字节原样回显。

use std::{
    fs,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    thread,
};

mod terminal {
    include!("../../../../plugins/terminal-pty/tests/fixtures/pty_probe.rs");

    pub fn run() -> std::io::Result<()> {
        main()
    }
}

fn echo(mut stream: TcpStream) -> io::Result<()> {
    let mut bytes = [0; 4096];
    loop {
        let length = stream.read(&mut bytes)?;
        if length == 0 {
            return Ok(());
        }
        stream.write_all(&bytes[..length])?;
    }
}

fn main() -> io::Result<()> {
    let data = Path::new("/gsm-data");
    if data.exists() {
        let sentinel = fs::read(data.join("input.txt"))?;
        fs::write(data.join("output.txt"), sentinel)?;
    }
    let listener = TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, 8080))?;
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            thread::spawn(move || {
                let _ = echo(stream);
            });
        }
    });
    terminal::run()
}
