use plugin_vm_common::{
    announce_ssh, credentials, DiskKind, Error, Runner, SecureBoot, Settings, State, Ui,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

const FIRMWARE: &str = "/usr/share/edk2/ovmf";

fn main() -> ExitCode {
    plugin_vm_common::main(boot)
}

fn boot(settings: &Settings, state: &State, runner: &Runner, ui: &mut Ui) -> Result<(), Error> {
    let mut qemu = command(settings, state, runner)?;
    for (at, (name, value)) in credentials(settings, runner, ui)?.into_iter().enumerate() {
        let line = format!("io.systemd.credential:{name}={value}");
        let file = runner.step(|| Ok(state.write(&format!("credential-{at}"), &line)?))?;
        qemu.arg("-smbios")
            .arg(format!("type=11,path={}", file.display()));
    }
    announce_ssh(settings, ui)?;
    runner.run(&mut qemu)
}

fn command(settings: &Settings, state: &State, runner: &Runner) -> Result<Command, Error> {
    let mut qemu = Command::new("qemu-system-x86_64");
    qemu.args([
        "-accel",
        "kvm",
        "-cpu",
        "host",
        "-smp",
        "4",
        "-m",
        &settings.ram,
    ])
    .args([
        "-netdev",
        "user,id=net0,hostfwd=tcp::2222-:22",
        "-device",
        "virtio-net-pci,netdev=net0",
        "-name",
        "buildc-vm",
    ]);
    let store = state.dir().join("vars.fd");
    if let Some(template) = vars_template(settings.secureboot) {
        let source = Path::new(FIRMWARE).join(template);
        runner.step(|| {
            fs::copy(&source, &store)
                .map_err(|err| Error::Failed(format!("could not copy {}: {err}", source.display())))
        })?;
    }
    qemu.args(firmware_args(settings.secureboot, &store));
    if settings.tpm {
        let socket = runner.step(|| Ok(start_swtpm(state.dir())?))?;
        qemu.arg("-chardev")
            .arg(format!("socket,id=chrtpm,path={}", socket.display()))
            .args([
                "-tpmdev",
                "emulator,id=tpm0,chardev=chrtpm",
                "-device",
                "tpm-tis,tpmdev=tpm0",
            ]);
    }
    let escaped_image = settings.image.replace(',', ",,");
    match settings.disk_kind() {
        Some(DiskKind::Qcow2) => qemu.args([
            "-snapshot",
            "-drive",
            &format!("file={escaped_image},format=qcow2,if=virtio"),
        ]),
        Some(DiskKind::Raw) => qemu.args([
            "-snapshot",
            "-drive",
            &format!("file={escaped_image},format=raw,if=virtio"),
        ]),
        Some(DiskKind::Iso) => {
            let disk = state.dir().join("disk.qcow2");
            runner.run(
                Command::new("qemu-img")
                    .args(["create", "-q", "-f", "qcow2"])
                    .arg(&disk)
                    .arg("64G"),
            )?;
            qemu.arg("-drive")
                .arg(format!("file={},format=qcow2,if=virtio", disk.display()))
                .args([
                    "-drive",
                    &format!("file={escaped_image},media=cdrom"),
                    "-boot",
                    "once=d",
                ])
        }
        None => {
            return Err(Error::Failed(format!(
                "{} is no .qcow2, .raw or .iso file",
                settings.image
            )))
        }
    };
    qemu.args(["-device", "virtio-vga", "-display", "gtk"]);
    Ok(qemu)
}

fn vars_template(secureboot: SecureBoot) -> Option<&'static str> {
    match secureboot {
        SecureBoot::Off => None,
        SecureBoot::Microsoft => Some("OVMF_VARS.secboot.fd"),
        // OVMF_VARS.fd enrolls no Secure Boot keys.
        SecureBoot::Setup => Some("OVMF_VARS.fd"),
    }
}

fn firmware_args(secureboot: SecureBoot, store: &Path) -> Vec<String> {
    match secureboot {
        SecureBoot::Off => vec![
            "-machine".into(),
            "q35".into(),
            "-drive".into(),
            format!("if=pflash,format=raw,readonly=on,file={FIRMWARE}/OVMF_CODE.fd"),
        ],
        SecureBoot::Microsoft | SecureBoot::Setup => vec![
            "-machine".into(),
            "q35,smm=on".into(),
            "-global".into(),
            "driver=cfi.pflash01,property=secure,value=on".into(),
            "-drive".into(),
            format!("if=pflash,format=raw,unit=0,readonly=on,file={FIRMWARE}/OVMF_CODE.secboot.fd"),
            "-drive".into(),
            format!("if=pflash,format=raw,unit=1,file={}", store.display()),
        ],
    }
}

fn start_swtpm(dir: &Path) -> Result<PathBuf, String> {
    let socket = dir.join("swtpm.sock");
    Command::new("swtpm")
        .args(["socket", "--tpm2", "--terminate", "--tpmstate"])
        .arg(format!("dir={}", dir.display()))
        .arg("--ctrl")
        .arg(format!("type=unixio,path={}", socket.display()))
        .stdin(Stdio::null())
        // The standard output of this program carries the plugin protocol.
        .stdout(std::io::stderr())
        .spawn()
        .map_err(|err| format!("swtpm did not start: {err}"))?;
    for _ in 0..50 {
        if socket.exists() {
            return Ok(socket);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "swtpm made no socket at {} within 5 seconds",
        socket.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_boot_boots_the_secure_firmware_from_the_copied_store() {
        let args = firmware_args(SecureBoot::Microsoft, Path::new("/tmp/state/vars.fd"));
        assert!(args.contains(&"q35,smm=on".to_string()));
        assert!(args.contains(&format!(
            "if=pflash,format=raw,unit=0,readonly=on,file={FIRMWARE}/OVMF_CODE.secboot.fd"
        )));
        assert!(args.contains(&"if=pflash,format=raw,unit=1,file=/tmp/state/vars.fd".to_string()));
        assert_eq!(
            vars_template(SecureBoot::Microsoft),
            Some("OVMF_VARS.secboot.fd")
        );
        assert_eq!(vars_template(SecureBoot::Setup), Some("OVMF_VARS.fd"));
    }

    #[test]
    fn without_secure_boot_no_variable_store_is_copied() {
        assert_eq!(vars_template(SecureBoot::Off), None);
        assert!(!firmware_args(SecureBoot::Off, Path::new("/x"))
            .iter()
            .any(|arg| arg.contains("secboot")));
    }
}
