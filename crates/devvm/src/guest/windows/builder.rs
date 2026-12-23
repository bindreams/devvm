//! Building the root layer of a Windows guest: Windows Setup, then the first-logon script, in as many launches of one
//! disk as the guest restarts.
//!
//! The ISO is installed from a qcow2 overlay that holds only its patched boot image, so Setup starts without a key
//! press and no copy of the ISO is made. The guest answers from a writable USB disk whose scripts install OpenSSH,
//! PowerShell and ssh-broker and write markers to the serial port ([`serial`]). Every guest restart is a VM process
//! exit (`no_reboot`), so the build relaunches, and goes on only while each launch moves forward. A VM process that
//! exits with a failure status ends the build.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use self::serial::{Launches, LogReader, Serial};
use super::WindowsGuest;
use super::expiry::{describe, expiry_from};
use super::pins::VIRTIO_WIN;
use super::templates::{self, AnswerInputs, TIME_ZONE};
use crate::access::session::humanly;
use crate::backend::{
    Backend, DeviceProfile, KillOutcome, LAYER_DISK, Machine, MachineExit, MachineSpec, Media, MediaFormat, MediaKind,
    PRINTED_NOTHING, Patch, process_remains, process_remains_text,
};
use crate::contain::Lifetime;
use crate::engine::build_dir::record_machine;
use crate::error::last_lines;
use crate::guest::{BaseBuilder, BuildCtx, GuestOs};
use crate::host::Host;
use crate::instance::record::InstanceId;
use crate::iso::{HeldIso, InstallIso, read_install_iso};
use crate::media::{SeedFile, read_files, write_cidata_image};
use crate::progress::{Task, Total};
use crate::recipe::Source;
use crate::recipe::hash::LayerKey;
use crate::store::fetch::Fetcher;
use crate::store::layers::{Generation, LayerDir, LayerMeta};
use crate::vm::{DEFAULT_CPUS, DEFAULT_MEMORY};
use crate::{Arch, Error, ErrorKind, GuestKind, Network, Result, random};

mod serial;

#[cfg(test)]
#[path = "builder_tests.rs"]
mod builder_tests;

#[cfg(all(test, any(windows, target_os = "macos")))]
#[path = "builder_frozen_tests.rs"]
mod builder_frozen_tests;

#[cfg(all(test, windows))]
#[path = "builder_windows_tests.rs"]
mod builder_windows_tests;

/// The directory of the build's own files below [`BuildCtx::work`].
const WORK_DIR: &str = "windows-base";
/// The overlay of the ISO, the answer disk and the machine's own files (QEMU's working directory and log), in it.
const OVERLAY: &str = "install.qcow2";
const ANSWER_DISK: &str = "answer.img";
const MACHINE_DIR: &str = "vm";

/// The smallest disk of a base. A qcow2 disk is sparse, so this costs nothing until it is written, and an instance
/// with a larger disk has C: extended at boot.
const MIN_DISK: u64 = 64 << 30;
/// Room left on the answer disk for the logs WinPE copies to it.
const ANSWER_SPARE: u64 = 8 << 20;

/// The phase name the first-logon script starts with: the marker that says Windows Setup is over. A test pins that the
/// script writes it.
const FIRST_LOGON: &str = "first logon";

/// How long the guest may go without a sign of life before the build fails naming what it waited for, and how often the
/// serial log is read for progress while the guest runs. A sign of life is the start of a launch or a marker of any
/// kind, so each bound is the longest gap allowed, per launch and per marker. A bound ends a wait on the guest, never
/// decides that the guest is done.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    /// Windows Setup, until the first-logon script's first marker. Measured: 22 to 40 minutes from the first launch to
    /// that marker.
    setup: Duration,
    /// The first-logon script, from its first marker to its end. Measured: about 4 minutes.
    first_logon: Duration,
    poll: Duration,
}

impl Default for Bounds {
    fn default() -> Bounds {
        Bounds {
            setup: Duration::from_secs(75 * 60),
            first_logon: Duration::from_secs(30 * 60),
            poll: Duration::from_secs(1),
        }
    }
}

/// Builds a Windows root layer from the ISO of an ISO root. It holds what [`BuildCtx`] does not carry: the downloader
/// of the virtio-win drivers and the backend whose machines it launches.
pub(crate) struct WindowsBuilder {
    fetcher: Arc<Fetcher>,
    backend: Arc<dyn Backend>,
    host: &'static dyn Host,
    bounds: Bounds,
}

impl WindowsBuilder {
    pub(crate) fn new(
        fetcher: Arc<Fetcher>,
        backend: Arc<dyn Backend>,
        host: &'static dyn Host,
        bounds: Bounds,
    ) -> WindowsBuilder {
        WindowsBuilder {
            fetcher,
            backend,
            host,
            bounds,
        }
    }
}

impl BaseBuilder for WindowsBuilder {
    fn build_base(&self, src: &Source, ctx: &BuildCtx, staging: &LayerDir) -> Result<LayerMeta> {
        let Source::Iso { product_key, .. } = src else {
            return Err(Error::new(
                ErrorKind::NotSupported,
                "a Windows base is built from an ISO, which the recipe's `from` must name",
            ));
        };
        let root = ctx
            .iso
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| Error::new(ErrorKind::Internal, "the build has no held ISO to install Windows from"))?;
        let install = read_install_iso(root)?;
        debug_assert!(
            product_key.is_none() || product_key.as_ref() == install.product_key(),
            "the build installs the recipe's product key when it gives one"
        );
        let expires = Build::prepare(self, ctx, staging, &install)?.run(install)?;
        // The store owns the key, the generation and the creation time; it reads only the expiry from what a base
        // builder returns.
        Ok(LayerMeta {
            key: LayerKey::from_bytes([0; 16]),
            generation: Generation::from_bytes([0; 16]),
            parent: None,
            created: SystemTime::UNIX_EPOCH,
            expires,
        })
    }

    fn definition_hash(&self, arch: Arch) -> [u8; 32] {
        templates::definition_hash(arch)
    }
}

/// What the build is waiting for: the bound that applies, and what an error calls it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Setup,
    FirstLogon,
}

/// A wait that ran past its bound.
struct Stall {
    awaited: &'static str,
    bound: Duration,
}

/// What the build waits for and since when: the clock of the bound that applies.
struct Watch {
    phase: Phase,
    /// The last sign of life: the start of the launch, or the last marker.
    since: Instant,
    /// Whether any progress marker has been seen: WinPE, which has no serial port, is over once one has.
    saw_marker: bool,
}

impl Watch {
    fn new(now: Instant) -> Watch {
        Watch {
            phase: Phase::Setup,
            since: now,
            saw_marker: false,
        }
    }

    /// A launch begins at `now`: its clock starts then, never earlier.
    fn launched(&mut self, now: Instant) {
        self.since = now;
    }

    /// The guest wrote the progress marker `phase`. The first-logon script's first marker ends Windows Setup.
    fn marker(&mut self, phase: &str) {
        self.saw_marker = true;
        if self.phase == Phase::Setup && phase.starts_with(FIRST_LOGON) {
            self.phase = Phase::FirstLogon;
        }
    }

    /// Takes in what the guest wrote, which was seen at `now`: a marker of any kind is a sign of life, so the clock
    /// restarts.
    fn observe(&mut self, written: &Serial, now: Instant) {
        for phase in &written.progress {
            self.marker(phase);
        }
        if *written != Serial::default() {
            self.since = now;
        }
    }

    fn marker_seen(&self) -> bool {
        self.saw_marker
    }

    /// The bound that has passed at `now`, if one has.
    fn stall(&self, bounds: &Bounds, now: Instant) -> Option<Stall> {
        let (awaited, bound) = match self.phase {
            Phase::Setup => ("Windows Setup", bounds.setup),
            Phase::FirstLogon => ("the first-logon script", bounds.first_logon),
        };
        (now.saturating_duration_since(self.since) > bound).then_some(Stall { awaited, bound })
    }
}

/// How a launch ended.
enum Exit {
    /// The VM process exited by itself, as the machine tells it.
    Exited(MachineExit),
    /// The VM was killed because [`Stall`]'s bound passed.
    Stalled(Stall),
}

/// How a launch's VM process ended, and what the host failed to read of it. Built only by the constructors, which
/// are the combinations that can happen.
struct End {
    /// How the process ended, when that is known.
    exit: Option<Exit>,
    /// The failure to read the process's status.
    status: Option<Error>,
    /// The failure to read the serial log, the latest one.
    log: Option<Error>,
}

impl End {
    /// The VM process exited by itself.
    fn exited(exited: MachineExit) -> End {
        End {
            exit: Some(Exit::Exited(exited)),
            status: None,
            log: None,
        }
    }

    /// The VM was killed because `stall`'s bound passed; `status` is the failure to read its status, which could not
    /// tell whether it had exited meanwhile.
    fn stalled(stall: Stall, status: Option<Error>) -> End {
        End {
            exit: Some(Exit::Stalled(stall)),
            status,
            log: None,
        }
    }

    /// The status could not be read.
    fn failed(error: Error) -> End {
        End {
            exit: None,
            status: Some(error),
            log: None,
        }
    }

    /// The log could not be read, so the wait stopped before an end was seen.
    fn unreadable(error: Error) -> End {
        End {
            exit: None,
            status: None,
            log: Some(error),
        }
    }

    /// The log was read again after the wait. Only the latest failure to read it is kept: one that failed at the wait
    /// stays when this read worked, and is replaced when it failed too.
    fn log_read_again(&mut self, read: Result<()>) {
        if let Err(error) = read {
            self.log = Some(error);
        }
    }
}

/// How a launch ended, once its markers are read.
enum Launched {
    /// The guest wrote `DEVVM-BASE-DONE` and powered off.
    Finished,
    /// The guest restarted, and made progress.
    Restarted,
}

/// What a launch came to. The rule for all of it lives here.
///
/// The headline is the guest's account, or else the end:
/// - A `DEVVM-BASE-FAILED=` marker is the headline whatever the end; a stop or a failing exit is named after it.
/// - `DEVVM-BASE-DONE` with a stop, a failing exit or an unread end or log is an error too: the disk may be incomplete.
/// - Without a marker of either kind, a stop or a failing exit is the headline, and a guest that powered off is
///   [`Launched::Restarted`], which [`Launches`] then judges.
///
/// These headlines have kind [`ErrorKind::Unavailable`]. When there is none, the first host failure is the headline
/// with its own kind. The host's failures (the VM process's status, the serial log) follow a headline once each,
/// separated by `; `; the first one's source is the result's source. A failing exit carries what QEMU printed.
/// An end with no exit and no failure is an [`ErrorKind::Internal`] error: nothing says how the launch ended. It keeps
/// the guest's `DEVVM-BASE-FAILED=` account in its message when the log holds one.
fn verdict(number: usize, end: End, serial: &Serial) -> Result<Launched> {
    let End { exit, status, log } = end;
    if exit.is_none() && status.is_none() && log.is_none() {
        let mut message = format!("launch {number} ended with no exit and no failure to read it");
        if let Some(why) = &serial.failed {
            message = format!("{}; {message}", guest_failed(why));
        }
        return Err(Error::new(ErrorKind::Internal, message));
    }
    let host: Vec<Error> = status.iter().chain(&log).cloned().collect();
    let powered_off = matches!(&exit, Some(Exit::Exited(exited)) if exited.status.success());
    let account = if let Some(why) = &serial.failed {
        let mut headline = guest_failed(why);
        if let Some(exit) = exit.as_ref().filter(|_| !powered_off) {
            headline.push_str(&format!("\n{}", ended(number, exit)));
        }
        Some(headline)
    } else if serial.done {
        if powered_off && host.is_empty() {
            return Ok(Launched::Finished);
        }
        Some(match &exit {
            Some(Exit::Stalled(stall)) => format!(
                "the guest reported done but did not power off within {}",
                humanly(stall.bound)
            ),
            Some(exit) if !powered_off => done_but(&ended(number, exit)),
            None => done_but("the launch's end could not be read"),
            Some(_) => done_but("the serial log could not be read to its end"),
        })
    } else {
        exit.as_ref().filter(|_| !powered_off).map(|exit| ended(number, exit))
    };
    let (error, rest) = match (account, host.split_first()) {
        // The account leads and names the host's first failure; the result carries that failure's serial log, tail
        // and source, whether or not it caused the account.
        (Some(account), Some((first, rest))) => (
            Error::naming(ErrorKind::Unavailable, first, |first| format!("{account}; {first}")),
            rest,
        ),
        (Some(account), None) => (Error::new(ErrorKind::Unavailable, account), &[][..]),
        (None, None) => return Ok(Launched::Restarted),
        (None, Some((first, []))) => return Err(first.clone()),
        (None, Some((first, rest))) => (first.clone(), rest),
    };
    let error = rest
        .iter()
        .fold(error, |error, other| error.with_step_naming(other, str::to_owned));
    Err(match &exit {
        Some(Exit::Exited(exited)) if !exited.status.success() => with_qemu_output(error, &exited.output),
        _ => error,
    })
}

/// How a launch ended, in a sentence.
fn ended(number: usize, exit: &Exit) -> String {
    match exit {
        Exit::Stalled(stall) => format!(
            "{} made no progress for {}; the guest was stopped",
            stall.awaited,
            humanly(stall.bound)
        ),
        Exit::Exited(exited) => format!("the VM process of launch {number} exited with {}", exited.status),
    }
}

fn guest_failed(why: &str) -> String {
    format!("the Windows guest failed to build the base: {why}")
}

fn done_but(ended: &str) -> String {
    format!("the guest wrote DEVVM-BASE-DONE, but {ended}, so the disk may be incomplete")
}

/// One build of a base: the files it made and what it has seen of the guest.
struct Build<'a> {
    builder: &'a WindowsBuilder,
    ctx: &'a BuildCtx,
    work: PathBuf,
    /// The layer's disk, which every launch boots.
    disk: PathBuf,
    answer: Media,
    virtio: PathBuf,
    /// The overlay of the ISO, attached to the first launch only.
    overlay: PathBuf,
    launches: Launches,
    /// The last `DEVVM-LICENSE=` line and when it was observed: the license's grace counts from the read.
    license: Option<(String, SystemTime)>,
    watch: Watch,
    /// The build as the person sees it: one task, whose status names the launch and the guest's last marker.
    task: Task<'a>,
    /// The launch in progress, which `task`'s status names.
    number: usize,
}

impl<'a> Build<'a> {
    /// Makes everything the launches boot: the answer disk, the overlay of the ISO and the layer's disk.
    fn prepare(
        builder: &'a WindowsBuilder,
        ctx: &'a BuildCtx,
        staging: &LayerDir,
        install: &InstallIso,
    ) -> Result<Build<'a>> {
        let task = ctx.progress.task("Windows base", Total::Unknown);
        let work = ctx.work.join(WORK_DIR);
        let machine_dir = work.join(MACHINE_DIR);
        std::fs::create_dir_all(&machine_dir)
            .map_err(|e| Error::io(ErrorKind::Io, format!("cannot create {}", machine_dir.display()), e))?;
        let virtio = builder.fetcher.fetch(&VIRTIO_WIN.artifact())?;

        let storage = builder.backend.storage();
        // QEMU is given the held file's own path: the name the ISO was opened by could be pointed elsewhere meanwhile.
        let backing = install.iso().final_path(builder.host)?;
        let patches: Vec<Patch> = install
            .boot_patches()
            .iter()
            .map(|patch| Patch {
                offset: patch.offset,
                bytes: patch.bytes.clone(),
            })
            .collect();
        let overlay = work.join(OVERLAY);
        storage.overlay_with_patches(&backing, &patches, &overlay)?;
        storage.create_blank_disk(
            ctx.resources.disk.map_or(MIN_DISK, |disk| disk.max(MIN_DISK)),
            ctx.arch,
            staging,
        )?;

        let password = random_password();
        let files = templates::answer_disk_files(&AnswerInputs {
            arch: ctx.arch,
            password: &password,
            image_index: install.image().index,
            language: &install.image().language,
            time_zone: TIME_ZONE,
            evaluation: install.evaluation(),
            product_key: install.product_key(),
        })?;
        let answer = write_cidata_image(
            builder.host,
            &files,
            MediaKind::UsbDisk,
            false,
            ANSWER_SPARE,
            &work.join(ANSWER_DISK),
        )?;
        Ok(Build {
            builder,
            ctx,
            disk: staging.path().join(LAYER_DISK),
            work,
            answer,
            virtio,
            overlay,
            launches: Launches::default(),
            license: None,
            watch: Watch::new(Instant::now()),
            task,
            number: 0,
        })
    }

    /// Launches the guest until it has finished, and returns when the base ends.
    fn run(mut self, install: InstallIso) -> Result<Option<SystemTime>> {
        // The guest activates an unlicensed evaluation edition, and an unlicensed one ends the build.
        let evaluation = install.evaluation();
        // The ISO is held until QEMU has opened it, which the first `resume` returning says.
        let mut held = Some(install.into_iso());
        let mut number = 0;
        let log = loop {
            number += 1;
            let log = self.work.join(format!("serial-{number}.log"));
            match self.launch(number, &log, &mut held)? {
                Launched::Finished => break log,
                Launched::Restarted => {}
            }
        };
        self.report_winpe_log_sizes();
        let Some((read, read_at)) = &self.license else {
            let error = Error::new(
                ErrorKind::Unavailable,
                "the guest finished without a DEVVM-LICENSE line, so when the base expires is not known",
            );
            return Err(self.ctx.keep_serial_log(&log, error));
        };
        // The serial log may say more than the read does, whatever the kind of the error.
        let expiry = expiry_from(read, evaluation, *read_at).map_err(|error| {
            let kind = error.kind();
            let error = error.with_context(kind, "the Windows base's license read");
            self.ctx.keep_serial_log(&log, error)
        })?;
        self.task.finish();
        Ok(expiry)
    }

    /// One launch of the machine, until its VM process exits.
    fn launch(&mut self, number: usize, log: &Path, held: &mut Option<HeldIso>) -> Result<Launched> {
        let spec = self.spec(number, log)?;
        self.number = number;
        self.task.status(format!("launch {number}"));
        let mut machine = self.builder.backend.launch(&spec)?;
        // Recorded before it runs, so a sweep after this process died finds it.
        let recorded = record_machine(self.builder.host, &self.ctx.work, GuestKind::Windows, &machine.record());
        if let Err(error) = recorded.and_then(|()| machine.resume()) {
            return after_kill(Err(error), machine.kill(None), log)
                .map_err(|error| self.ctx.keep_serial_log(log, error));
        }
        // The ISO is open in QEMU once `resume` has returned: `Machine::resume` completes a command of QEMU's main
        // loop, which starts after `qemu_init` has opened every drive.
        drop(held.take());
        let mut reader = LogReader::new(log);
        self.watch.launched(Instant::now());
        let end = self.wait(&mut *machine, &mut reader);
        // The VM is gone, killed or exited: this removes what it left outside its directory.
        let killed = machine.kill(None);
        // Every error from here on goes through `fail`.
        self.conclude(number, end, killed, &mut reader, log)
            .map_err(|error| self.fail(error, log))
    }

    /// What a launch that has ended came to, once the log's tail is read again: a wait that failed has left markers
    /// unread, and `fail` tells WinPE's logs from the first-logon script's by the markers seen. A VM process that is
    /// gone (it exited, or the kill worked) writes no more, so its last line is read whole; one that may still be
    /// writing gives its complete lines only. A failure to read it at the wait stays unless this read fails too.
    /// [`verdict`] holds the rule.
    fn conclude(
        &mut self,
        number: usize,
        mut end: End,
        killed: Result<KillOutcome>,
        reader: &mut LogReader,
        log: &Path,
    ) -> Result<Launched> {
        let exited = matches!(end.exit, Some(Exit::Exited(_)));
        end.log_read_again(reader.poll(killed.is_ok() || exited).map(|rest| self.observe(&rest)));
        let serial = reader.whole();
        let outcome = verdict(number, end, serial).and_then(|launched| {
            // A guest that restarted must have moved forward since the launches before.
            if let Launched::Restarted = launched {
                self.launches.note(serial)?;
            }
            Ok(launched)
        });
        after_kill(outcome, killed, log)
    }

    /// `error` of a launch whose serial log is `log`: keeps a copy of the log, and adds the log's end and, while no marker
    /// has been written, what WinPE left on the answer disk.
    fn fail(&self, error: Error, log: &Path) -> Error {
        self.with_winpe_logs(self.ctx.keep_serial_log(log, error))
    }

    /// The spec of launch `number`: the install media only in the first.
    fn spec(&self, number: usize, serial_log: &Path) -> Result<MachineSpec> {
        let arch = self.ctx.arch;
        let accel = self
            .builder
            .host
            .accelerator(arch)
            .map_err(|unavailable| Error::new(ErrorKind::Unavailable, unavailable.to_string()))?;
        let mut media = Vec::new();
        if number == 1 {
            media.push(Media {
                path: self.overlay.clone(),
                kind: MediaKind::Cdrom,
                boot_index: Some(1),
                readonly: true,
                format: MediaFormat::Qcow2,
            });
        }
        media.push(Media {
            path: self.virtio.clone(),
            kind: MediaKind::Cdrom,
            boot_index: None,
            readonly: true,
            format: MediaFormat::Raw,
        });
        media.push(self.answer.clone());
        Ok(MachineSpec {
            id: InstanceId::random(),
            dir: self.work.join(MACHINE_DIR),
            arch,
            accel,
            cpus: self.ctx.resources.cpus.unwrap_or(DEFAULT_CPUS),
            memory: self.ctx.resources.memory.unwrap_or(DEFAULT_MEMORY),
            network: Network::Nat,
            disk: self.disk.clone(),
            media,
            profile: DeviceProfile {
                no_reboot: true,
                ..WindowsGuest.device_profile(arch)
            },
            firmware: None,
            forwards: Vec::new(),
            serial_log: serial_log.to_owned(),
            lifetime: Lifetime::DiesWithOwner,
        })
    }

    /// Waits until the machine's VM process exits, reporting the guest's progress as it writes it, and returns how it
    /// ended. The wait ends with [`Exit::Stalled`] when the guest gives no sign of life within the bound of the phase
    /// it is in: the bound ends the wait for an event that may never happen, and the error that follows names it. A
    /// status that cannot be read ends it with that failure, and a log that cannot be read, with that failure and no
    /// exit; [`Build::conclude`] reads the log again. The caller kills the VM.
    fn wait(&mut self, machine: &mut dyn Machine, reader: &mut LogReader) -> End {
        loop {
            // The status is read before anything can reap the process.
            match machine.try_wait() {
                Err(error) => return End::failed(error),
                Ok(Some(status)) => return End::exited(status),
                Ok(None) => {}
            }
            match reader.poll(false) {
                Ok(written) => self.observe(&written),
                Err(error) => return End::unreadable(error),
            }
            if let Some(stall) = self.watch.stall(&self.builder.bounds, Instant::now()) {
                // The process may have exited since the status was read, and an exit wins over a stall: the guest
                // that finished as its bound passed has finished.
                return match machine.try_wait() {
                    // The stall happened and the VM is killed for it: the status failure is named beside it.
                    Err(error) => End::stalled(stall, Some(error)),
                    Ok(Some(exited)) => End::exited(exited),
                    Ok(None) => End::stalled(stall, None),
                };
            }
            std::thread::sleep(self.builder.bounds.poll);
        }
    }

    /// Takes in what the guest wrote: reports each marker and the license read in plain words, and keeps the last
    /// license read. Any of it restarts the clock of the bound, and only a progress marker moves the phase: the
    /// first-logon script's first one starts that phase.
    fn observe(&mut self, written: &Serial) {
        for phase in &written.progress {
            self.task.status(format!("launch {}: {phase}", self.number));
        }
        self.watch.observe(written, Instant::now());
        if let Some(license) = &written.license {
            self.task
                .status(format!("launch {}: {}", self.number, describe(license)));
            self.license = Some((license.clone(), self.ctx.clock.now()));
        }
    }

    /// Says how much of the answer disk's spare room the logs WinPE copied to it use: a log that did not fit is lost,
    /// never the build, so this is where the room is found too small.
    fn report_winpe_log_sizes(&self) {
        match self.winpe_logs() {
            Ok(files) => self.ctx.progress.debug(&format!(
                "Windows base: WinPE logs use {} of {ANSWER_SPARE} bytes of the answer disk",
                files.iter().map(|file| file.bytes.len()).sum::<usize>()
            )),
            Err(read) => self.ctx.progress.warn(&format!(
                "Windows base: cannot read the logs on the answer disk: {}",
                read.message()
            )),
        }
    }

    /// The logs `winpe.cmd` copied to the answer disk, those that are there.
    fn winpe_logs(&self) -> Result<Vec<SeedFile>> {
        let names = templates::log_files();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        read_files(&self.work.join(ANSWER_DISK), &paths)
    }

    /// `error`, with what WinPE wrote to the answer disk when the guest has not yet written any marker: WinPE has no
    /// serial port, so this is where a failure in it is told.
    fn with_winpe_logs(&self, error: Error) -> Error {
        if self.watch.marker_seen() {
            return error;
        }
        with_winpe_files(error, self.winpe_logs())
    }
}

/// `error` with `logs`, what was read of WinPE's logs on the answer disk: a tail for each log, or a step when there is
/// none or the read failed.
fn with_winpe_files(mut error: Error, logs: Result<Vec<SeedFile>>) -> Error {
    match logs {
        Ok(files) if files.is_empty() => error.with_step("the answer disk holds none of WinPE's logs"),
        Ok(files) => {
            for file in &files {
                let lines = last_lines(&String::from_utf8_lossy(&file.bytes));
                let lines = if lines.is_empty() { EMPTY_LOG } else { lines.as_str() };
                error.append_tail(
                    &format!("{} ({} bytes), last lines", file.name, file.bytes.len()),
                    lines,
                );
            }
            error
        }
        Err(read) => error.with_step_naming(&read, |read| {
            format!("the logs on the answer disk cannot be read ({read})")
        }),
    }
}

/// What stands for the lines of a WinPE log that holds no text (none, or only blank lines).
const EMPTY_LOG: &str = "(no text)";

/// `outcome` of a launch whose VM process was then killed with `killed`. A failed outcome stays the headline and names
/// a kill that failed after it: the tree kill may have left a descendant running. An outcome that went well is the
/// kill's error. A kill that left the host's process for the VM holding `serial_log` is no end of the machine either.
fn after_kill<T>(outcome: Result<T>, killed: Result<KillOutcome>, serial_log: &Path) -> Result<T> {
    match (outcome, killed) {
        (Err(error), Err(kill)) => Err(error.with_step_naming(&kill, |kill| {
            format!("cleaning up failed as well, so a VM process that may still run remains ({kill})")
        })),
        (outcome, Ok(KillOutcome::Ended)) => outcome,
        (Err(error), Ok(KillOutcome::ProcessRemains)) => {
            let remains = process_remains_text(serial_log, error.serial_log());
            Err(error.with_step(remains))
        }
        (Ok(_), Ok(KillOutcome::ProcessRemains)) => Err(process_remains(serial_log)),
        (Ok(_), Err(kill)) => Err(kill),
    }
}

/// `error` of a launch whose VM process failed, with the last lines of what QEMU printed in it, or the note that it
/// printed nothing.
fn with_qemu_output(mut error: Error, output: &str) -> Error {
    if output.trim().is_empty() {
        error.append_tail("QEMU's output", PRINTED_NOTHING);
        return error;
    }
    error.with_tail("QEMU's output", output)
}

/// The password of the guest's account and its autologon: random for each build and never stored by devvm (the guest
/// accepts SSH keys only). It has an upper-case letter, a lower-case letter, a digit and a symbol, so that no password
/// policy refuses it.
fn random_password() -> String {
    format!("Dv1!{}", hex::encode(random::bytes::<16>()))
}
