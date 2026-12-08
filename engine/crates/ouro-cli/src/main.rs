use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = ouro_cli::run(&args, &mut std::io::stdin().lock() as &mut dyn Read);
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    std::process::exit(out.exit);
}
