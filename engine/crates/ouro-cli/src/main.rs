use std::io::{Read, Write};

fn main() {
    #[cfg(windows)]
    if let Some(result) = ouro_daemon::observe_foreground_exit() {
        if let Err(error) = result {
            eprintln!("Cannot confirm foreground exit: {error}");
            std::process::exit(1);
        }
        return;
    }
    ouro_core::panics::end_process_on_panic();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stdout: Box<dyn std::io::Write + Send> = Box::new(std::io::stdout());
    let mut printed = Ok(());
    let out = ouro_cli::run_printing(
        &args,
        &mut std::io::stdin().lock() as &mut dyn Read,
        Some(stdout),
        |out| printed = print(out),
    );
    if let Err(error) = printed {
        let _ = writeln!(std::io::stderr(), "Cannot print the answer: {error}");
        std::process::exit(1);
    }
    std::process::exit(out.exit);
}

fn print(out: &ouro_cli::Output) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    stdout.write_all(out.stdout.as_bytes())?;
    stdout.flush()?;
    std::io::stderr().write_all(out.stderr.as_bytes())
}
