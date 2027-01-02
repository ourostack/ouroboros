use ouro_cli::printing::print;
use std::io::Read;

fn main() {
    #[cfg(windows)]
    if let Some(result) = ouro_daemon::observe_foreground_exit() {
        if let Err(error) = result {
            print(
                std::io::stderr(),
                &format!("Cannot confirm foreground exit: {error}\n"),
            );
            std::process::exit(1);
        }
        return;
    }
    // Before this login's own files are looked at: it may be one that has no Ouro.
    #[cfg(target_os = "macos")]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some((first, rest)) = args.split_first()
            && first == ouro_cli::BLUEBUBBLES_HELPER
        {
            std::process::exit(ouro_cli::bluebubbles_helper(rest));
        }
    }
    ouro_core::panics::end_process_on_panic();
    if let Err(error) = ouro_cli::track_installation() {
        eprintln!("{error}");
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // launchd starts this, not a person, so no command list has it.
    #[cfg(unix)]
    if let Some(("messages-door", rest)) = args.split_first().map(|(a, rest)| (a.as_str(), rest)) {
        std::process::exit(ouro_cli::messages_door(rest));
    }
    if let Err(out) = ouro_cli::prepare_process(&args) {
        print!("{}", out.stdout);
        eprint!("{}", out.stderr);
        std::process::exit(out.exit);
    }
    // A later version's daemon starts this for each command that has to outlive it. This one only
    // has to answer, for a daemon of that version that is still there when it is put back.
    if let [run, folder] = &args[..]
        && run == "run-command"
    {
        let ran = ouro_daemon::Apart::at(folder).run();
        if let Err(why) = &ran {
            eprintln!("{why}");
        }
        std::process::exit(i32::from(ran.is_err()));
    }
    let stdout: Box<dyn std::io::Write + Send> = Box::new(std::io::stdout());
    let out = ouro_cli::run_printing(
        &args,
        &mut std::io::stdin().lock() as &mut dyn Read,
        Some(stdout),
        |out| {
            print(std::io::stdout(), &out.stdout);
            print(std::io::stderr(), &out.stderr);
        },
    );
    std::process::exit(out.exit);
}
