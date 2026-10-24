//! Binary entry point. Stage order lives in `pipeline::run`; do not
//! call modules directly from here (the pipeline owns the ordering).

use metricar::pipeline;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let snapshot_path = args.get(1).cloned().unwrap_or_else(|| "samples.txt".to_owned());

    let exit = match pipeline::run(&snapshot_path, &metricar::config::load_override()) {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(err) => {
            eprintln!("metricar: {err}");
            2
        }
    };
    std::process::exit(exit);
}
