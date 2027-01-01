//! Test helper, not shipped: `check_file FILE NEEDLE` exits 0 when FILE contains NEEDLE.
//! Used as a portable check command in the binary tests, so they need no shell or Unix tools.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, file, needle] = args.as_slice() else {
        eprintln!("usage: check_file FILE NEEDLE");
        std::process::exit(2);
    };
    match std::fs::read_to_string(file) {
        Ok(text) if text.contains(needle.as_str()) => {}
        Ok(_) => {
            eprintln!("{file} does not contain {needle}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("cannot read {file}: {e}");
            std::process::exit(1);
        }
    }
}
