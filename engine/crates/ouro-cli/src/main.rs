use std::io::Read;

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
    if let Err(error) = ouro_cli::track_installation() {
        eprintln!("{error}");
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stdout: Box<dyn std::io::Write + Send> = Box::new(std::io::stdout());
    let out = ouro_cli::run_with(
        &args,
        &mut std::io::stdin().lock() as &mut dyn Read,
        Some(stdout),
    );
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    std::process::exit(out.exit);
}
