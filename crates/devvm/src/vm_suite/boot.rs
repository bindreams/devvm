//! Boots that cannot finish, on real firmware and a real kernel: `up` ends at once, naming the cause.

use super::fixture::{Up, VmEngine, guest_options, vm_engine};
use super::waits::{ANSWER_BOUND, awaiting};
use crate::recipe::{Flattened, Resources, Source};
use crate::store::layers::Built;
use crate::store::layers::layers_tests::{key, request};
use crate::{Arch, BuildOptions, Error, ErrorKind, GuestKind, Image};

/// An image whose disk is empty.
fn blank_image(vm: &VmEngine) -> Image {
    let backend = vm.engine.backends().for_guest(GuestKind::Linux).unwrap();
    let chain = vm
        .engine
        .store()
        .unwrap()
        .build(&request(key(1)), None, |staging| {
            backend
                .storage()
                .create_blank_disk(8 << 20, Arch::host(), staging.dir)?;
            Ok(Built::default())
        })
        .unwrap();
    let flat = Flattened {
        name: "blank".to_owned(),
        guest: GuestKind::Linux,
        root: Source::Embedded("blank".to_owned()),
        resources: Resources::default(),
        steps: Vec::new(),
    };
    Image::from_chain(vm.engine.clone(), chain, &flat, Arch::host())
}

/// The error of an `up` of `image` as `name`, whose guest never answers.
fn failed_up(image: &Image, name: &str) -> Error {
    let _watch = awaiting(format!("the failure of `up {name}`"), 2 * ANSWER_BOUND);
    Up::new(image, name, &guest_options())
        .err()
        .expect("the guest never answers")
}

#[skuld::test]
fn a_start_of_a_blank_disk_fails_at_the_firmware_shell_naming_it(#[fixture(vm_engine)] vm: &VmEngine) {
    let error = failed_up(&blank_image(vm), "blank");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("stopped at the UEFI shell"), "{error}");
    assert_eq!(
        error.message().matches("the end of the serial log").count(),
        1,
        "{error}"
    );
}

#[skuld::test]
fn a_start_of_a_guest_whose_kernel_panics_fails_naming_the_panic(#[fixture(vm_engine)] vm: &VmEngine) {
    // The cloud image's own `panic=-1` reboots at a panic; the last `panic=` of the command line counts.
    let recipe = vm.recipe(&[
        "run: echo 'GRUB_CMDLINE_LINUX=\"init=/bin/false panic=0\"' | sudo tee /etc/default/grub.d/99-panic.cfg && sudo update-grub",
    ]);
    let image = vm.engine.build(&recipe, &BuildOptions::default()).unwrap();

    let error = failed_up(&image, "panics");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(
        error
            .message()
            .contains("the guest kernel panicked: Attempted to kill init!"),
        "{error}"
    );
    assert_eq!(
        error.message().matches("the end of the serial log").count(),
        1,
        "{error}"
    );
}
