use std::io::Read;

fn main() {
    ouro_core::panics::end_process_on_panic();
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
