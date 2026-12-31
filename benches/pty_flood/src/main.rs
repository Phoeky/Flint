//! Only fixed synthetic workloads. No shell, project directory, or arbitrary arguments.
#[cfg(any(windows, unix))]
mod workload;

#[cfg(any(windows, unix))]
fn main() -> std::io::Result<()> {
    workload::main()
}

#[cfg(not(any(windows, unix)))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::other("unsupported PTY platform"))
}
