//! picochili CLI. Exit codes: 0 ok, 2 usage/config, 3 policy, 4 upstream,
//! 5 resource limit, 6 storage/recovery fault.
#![forbid(unsafe_code)]

fn main() {
    picochili::monitoring::mark_process_start();
    let code = picochili::run_with_args(std::env::args_os());
    std::process::exit(code);
}
