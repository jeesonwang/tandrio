use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

fn park() {
    let _ = io::stdin().read_to_end(&mut Vec::new());
}

fn write_oversized() -> io::Result<()> {
    const OVERFLOW: usize = 8 * 1024 * 1024 + 1;
    let chunk = vec![b'X'; 64 * 1024];
    let mut stdout = io::stdout().lock();
    let mut remaining = OVERFLOW;
    while remaining > 0 {
        let n = chunk.len().min(remaining);
        stdout.write_all(&chunk[..n])?;
        remaining -= n;
    }
    stdout.flush()
}

fn main() {
    match std::env::var("FIXTURE_MODE").ok().as_deref() {
        Some("invalid_json") => {
            let _ = writeln!(io::stdout(), "this is not json");
            let _ = io::stdout().flush();
            park();
        }
        Some("oversized") => {
            let _ = write_oversized();
            park();
        }
        Some("stderr") => loop {
            let _ = writeln!(io::stderr(), "{}", "stderr-flood".repeat(64));
            thread::sleep(Duration::from_millis(1));
        },
        _ => park(),
    }
}
