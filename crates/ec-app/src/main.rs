//! `ecran-comun-app`: the setups menu (`docs/setups.md` sections 0 and 6).
mod app;

fn main() {
    let launch = match ec_app::args::parse(std::env::args().skip(1)) {
        Ok(launch) => launch,
        Err(e) => {
            eprintln!("ecran-comun-app: {e}\n\n{}", ec_app::args::USAGE);
            std::process::exit(2);
        }
    };
    if launch.help {
        println!("{}", ec_app::args::USAGE);
        return;
    }
    std::process::exit(app::run(launch));
}
