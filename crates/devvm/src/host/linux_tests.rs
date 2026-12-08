use crate::Arch;
use crate::host::current;

#[skuld::test]
fn accelerator_on_linux_names_the_os() {
    for arch in [Arch::Amd64, Arch::Arm64] {
        let missing = current().accelerator(arch).unwrap_err().missing;
        assert_eq!(
            missing,
            format!(
                "{} hosts are not supported in this version of devvm",
                std::env::consts::OS
            )
        );
    }
}
