use clap::Parser;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[link(name = "mimalloc")]
unsafe extern "C" {
    fn mi_process_init();
}

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // SAFETY: mimalloc's process initializer takes no arguments and is idempotent.
    unsafe {
        mi_process_init();
    }

    if let Err(error) = bebop_bemu::sim::run::run(bebop_bemu::sim::run::Args::parse(), &simulation::SIMULATION) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
