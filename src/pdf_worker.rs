//! `ferrox-pdf-worker`: reads one PDF from stdin and writes its text to
//! stdout. Ferrox starts it from beside its own executable; it holds no
//! browser code, so a hostile PDF is parsed by a program that has no cookies,
//! no profile and no pages. See `crates/ferrox-pdf`.

fn main() -> std::process::ExitCode {
    ferrox_pdf::worker_main()
}
