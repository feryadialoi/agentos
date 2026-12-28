import pathlib

path = pathlib.Path("src/plan.rs")
path.write_text(path.read_text().replace('"v" => PruneMode::Aggressive', '"v" => PruneMode::Vetted'))
