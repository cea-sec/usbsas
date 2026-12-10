# usbsas kiosk deployment

This documentation describes how to deploy a usbsas kiosk (or "sheep dip")
station: a dedicated machine that boots directly to the usbsas interface, on
which users can't do anything else than transferring files between USB devices.

usbsas only protects the station against what comes through the USB ports
(see the [threat model](./architecture.md#threatmodel)). The rest of the
system has to be hardened as well.

* [Overview](#overview)
* [Hardware and firmware](#hardware)
* [Operating system installation](#os)
* [usbsas installation](#installation)
* [Kernel modules](#modules)
* [usbsas configuration](#configuration)
* [System hardening](#hardening)
    * [Secure boot](#secureboot)
    * [Disk encryption with TPM unlock](#tpm)
    * [Kernel](#kernel)
    * [DMA protection](#dma)
    * [File systems](#filesystems)
    * [Accounts and access](#accounts)
    * [Network](#network)
    * [Updates and logs](#updates)

## <a name="overview">Overview</a>

A secure station combines several layers, each one covered below:

| Layer | Goal | Means |
|-------|------|-------|
| Hardware and firmware | Nobody can boot something else or tamper with the machine | Firmware password, boot order locked, unused interfaces disabled, physical protection |
| Boot chain | Only the expected system boots | UEFI Secure Boot, locked bootloader and kernel command line |
| Storage | The disk can't be read or modified offline | Full disk encryption, unlocked automatically by the TPM only if the boot chain is the expected one |
| Kernel | Devices are handled by usbsas, not by the kernel | Mass storage, file system and HID modules disabled, kernel hardening |
| usbsas | Untrusted devices are handled in sandboxed processes | usbsas packages, configuration |
| System | Users are confined to the interface | Kiosk session, no local login, restricted remote administration, firewall |
| Operations | The station stays up to date and transfers are traceable | Security updates, central logs, reports |

## <a name="hardware">Hardware and firmware</a>

- Use a **dedicated machine**, used for nothing else.
- Set a **firmware (UEFI) administrator password**, so the settings below can't
  be changed.
- **Only boot from the internal disk**: disable boot from USB, optical drives
  and the network (PXE).
- **Disable what isn't needed**: Wi-Fi, Bluetooth, camera, microphone, memory
  card readers, unused USB controllers and ports (see [Wi-Fi and
  Bluetooth](#wireless) for what to do if the firmware can't).
- **Only keep the screen in use**: the interface spreads over every connected
  video output (with cage's default `extend` mode), and some machines report
  outputs as connected with nothing plugged in, which leaves part of the
  interface out of the screen. Disable the other outputs in the firmware if
  needed, or with a kernel command line.
- **Protect against DMA attacks**: disable Thunderbolt / external PCIe if not
  needed, enable the IOMMU (VT-d / AMD-Vi) and the kernel DMA protection (see
  [DMA protection](#dma)).
- Enable the **TPM 2.0** (needed for [automatic disk
  unlock](#tpm)) and **Secure Boot** (see [below](#secureboot)).
- Keep the **firmware up to date**.
- **Physically protect the machine**: lock the case (and enable chassis
  intrusion detection if available), make the internal ports and buttons
  unreachable, only expose the USB ports users need. Label them ("source",
  "destination"): usbsas can enforce these roles with [USB port
  assignment](./configuration.md#usbport).

## <a name="os">Operating system installation</a>

Install a minimal **Debian 13 (trixie)**:

- no desktop environment and no other services than the ones needed (only "SSH
  server" if the station is administered remotely, see [Accounts and
  access](#accounts)),
- with **encrypted partitions**, the passphrase chosen here becomes the
  recovery key once the [TPM unlock](#tpm) is set up,
- with a **UEFI** installation, needed for Secure Boot.

The working files of usbsas (`/var/lib/usbsas` by default) contain the users'
files during transfers: keep them on the encrypted disk, or in memory (tmpfs, if
the station has enough memory: about twice the size of the largest transfer). A
tmpfs counts as memory of the service, whose limits must be raised accordingly
(see [services hardening](./configuration.md#serviceshardening)).

## <a name="installation">usbsas installation</a>

### <a name="packages">Packages</a>

Debian packages (amd64) can be downloaded from the [release
page](https://github.com/cea-sec/usbsas/releases/latest) or
[built](./build.md#packages).

#### <a name="debserver">usbsas-server</a>

The usbsas server and its processes (in `/usr/libexec`), the configuration
file (`/etc/usbsas/config.toml`) and the `usbsas-server` systemd service.

When installed, it creates the `usbsas` user, which runs the server, installs a
udev rule giving this user the ownership of USB mass storage devices, a
modprobe configuration preventing the `usb_storage` and `uas` modules from
loading, as well as the drivers of other USB devices a station doesn't need
(see [Kernel modules](#modules)), and the [kernel hardening sysctls](#kernel), applied at the next boot.

#### <a name="debkiosk">usbsas-kiosk</a>

The graphical interface and the `usbsas-client` systemd service, which starts
it in full screen in the [cage](https://github.com/cage-kiosk/cage) kiosk
compositor, on tty2. It depends on `usbsas-server`.

When installed, it creates the `usbsas-client` user, which runs the interface,
and masks the login prompt (getty) of tty2.

#### <a name="debhid">usbsas-hid</a>

A minimal HID driver running in user space, which replaces the kernel HID
drivers to protect the station against "BadUSB" devices: it only handles
pointer motion and left click (mice and touch screens), **keyboards are
ignored**. Left click is all the interface needs. It depends on
`usbsas-kiosk`.

When installed, it creates the `usbsas-hid` user and installs:

- the `hid-dealer` systemd service, which starts a driver process for each HID
  device plugged (on an allowed port, if `ports_hid` is configured), with at
  most 3 devices handled at a time,
- a udev rule giving the `usbsas-hid` user the ownership of HID devices and of
  `/dev/uinput`, and a `modules-load.d` file loading the `uinput` module,
- a modprobe configuration preventing the kernel HID, mouse and keyboard
  drivers from loading (`hid`, `usbhid`, `hid_generic`, `hid_multitouch`,
  `usbmouse`, `mousedev`, `psmouse`, `atkbd`, `i8042`).

Installing it is recommended. Without it, the kernel drivers handle mice and
keyboards, so a malicious device pretending to be a keyboard could type
commands.

**Warning**: once `usbsas-hid` is installed, keyboards no longer work, on the
console as well (the kernel keyboard drivers are disabled, including in the
initramfs). Keep another way to administer the station, such as SSH (see
[Accounts and access](#accounts)), before rebooting. This also applies to an
encrypted disk without [TPM unlock](#tpm): the passphrase can't be typed at
boot anymore.

#### <a name="debanalyzer">usbsas-analyzer-server</a>

The **demo** analyzer server (ClamAV), see
[configuration](./configuration.md#remote). It isn't meant for production: a
production station should use a dedicated analysis platform, on another
machine.

#### usbsas-tools

The [administration tools](./configuration.md#tools). They aren't needed on a
production station.

### Installation

**Warning**: once these packages are installed and the services enabled, the
station boots to the usbsas interface and, with `usbsas-hid`, keyboards no
longer work. Make sure you have another way to administer it (SSH for
instance, see [Accounts and access](#accounts)) before rebooting. If the disk
is encrypted, set up the [TPM unlock](#tpm) first: otherwise the passphrase
can't be typed at boot and the station won't start.

```shell
$ sudo apt install ./usbsas-server_X.Y.Z-1_amd64.deb \
                   ./usbsas-kiosk_X.Y.Z-1_amd64.deb \
                   ./usbsas-hid_X.Y.Z-1_amd64.deb
```

Configure usbsas (see [below](#configuration)), then enable the services and
reboot:

```shell
$ sudo systemctl enable usbsas-server.service usbsas-client.service hid-dealer.service
$ sudo reboot
```

The station boots to the usbsas interface.

## <a name="modules">Kernel modules</a>

The kernel must leave USB devices to usbsas, and refuse every other kind of
USB device a malicious device could pretend to be. The packages prevent these
modules from loading (`install <module> /bin/false`, which also blocks the
modules depending on them):

- `usbsas-server` (`/etc/modprobe.d/usbsas.conf`):
  - mass storage: `usb_storage`, `uas`,
  - network adapters and modems: `usbnet` (and so `cdc_ether`, `cdc_ncm`,
    `rndis_host`, `asix`, `ax88179_178a`, `qmi_wwan`...), `r8152`, `lan78xx`,
    `ipheth`, `cdc_wdm`,
  - serial adapters and modems: `usbserial`, `ftdi_sio`, `pl2303`, `cp210x`,
    `ch341`, `option`, `cdc_acm`,
  - audio and video: `snd_usb_audio`, `uvcvideo`, `gspca_main`,
  - printers and instruments: `usblp`, `usbtmc`,
  - USB/IP: `usbip_core`,
  - Wi-Fi and Bluetooth, internal adapters included: `cfg80211`, `mac80211`,
    `bluetooth`, `btusb` (see [Wi-Fi and Bluetooth](#wireless)),
- `usbsas-hid`: the HID, mouse and keyboard drivers.

The packages update the initramfs so that these modules can't be loaded early
at boot either. If the station needs one of them, for instance a USB Ethernet
adapter or a USB-C dock (`r8152`, `usbnet`), remove its line from
`/etc/modprobe.d/usbsas.conf` (the package keeps your changes) and run
`update-initramfs -u`.

Block the other modules the station doesn't need the same way, in a file of
`/etc/modprobe.d/`, for instance the file systems it doesn't use: `vfat`,
`exfat`, `ntfs3`, `hfsplus`, `udf`, `isofs`... (usbsas never mounts file
systems).

A **custom kernel** built without these drivers, or without loadable module
support, is even better. Otherwise, once the system has booted, module loading
can be disabled altogether (see [Kernel](#kernel)).

`lsmod` shows the loaded modules: plug devices of every kind on the station and
check that none of these drivers gets loaded. The `kernel_modules` check of the
[Security indicator](./configuration.md#graphicalinterface) verifies that the
mass storage and HID drivers aren't loaded nor built in the running kernel.

## <a name="configuration">usbsas configuration</a>

Edit `/etc/usbsas/config.toml`, the options are described in the
[configuration documentation](./configuration.md). For a kiosk station, pay
attention to:

- **Analyzer**: configure a real analysis platform (`[analyzer]`), not the demo
  server, and enable the analysis for every destination.
- **Remote servers**: set up their certificates and the station's trust store
  (see [certificates](./pki.md)), and use Kerberos authentication if available
  (`krb_service_name`).
- **USB ports**: restrict sources, destinations and HID devices to dedicated
  ports (`[usb_port_accesses]`, use `usbsas-devmonitor` to find their paths).
- **User identification**: replace the placeholder identifier with one that
  identifies users (see [User identification](./configuration.md#identifier)).
- **Reports**: write them on the destination and locally (`[report]`) for
  traceability.
- **Filters** and **maximum depth**: adjust them to your needs.
- **Commands**: the `[command]` and `[post_copy]` commands aren't sandboxed,
  only use trusted programs that handle untrusted files safely.

For a station whose kernel is known to support landlock (check that `landlock`
is listed in `/sys/kernel/security/lsm`), consider building usbsas with the `usbsas-sandbox/landlock-enforce` feature,
so that a process fails instead of running without its landlock rules (see
[build options](./build.md#options)).

## <a name="hardening">System hardening</a>

This section describes what should be done, more than how: details depend on the
hardware and on your  policies. Hardening guides like the [ANSSI configuration
recommendations for GNU/Linux
systems](https://messervices.cyber.gouv.fr/guides/recommandations-de-securite-relatives-un-systeme-gnulinux)
or the [Kernel Self Protection Project](https://kspp.github.io/) give more
details.

### <a name="secureboot">Secure boot</a>

UEFI Secure Boot ensures that only signed bootloaders and kernels are
executed, so the station can't be made to boot a modified system.

- Enable Secure Boot in the firmware. Enroll your own keys (and remove the
  default ones) and sign the boot chain yourself. A custom kernel must be signed
  (with a key enrolled in the firmware).
- With Secure Boot, the Debian kernel enables its **lockdown** mode, which,
  among other things, prevents root from modifying the running kernel.
- **Lock the kernel command line**: anyone able to edit it at boot (e.g.
  `init=/bin/sh`) bypasses the rest of the hardening. Set a GRUB password and
  disable its menu and editor, or better, boot a signed **unified kernel image**
  (UKI) embedding the kernel, the initramfs and the command line.

### <a name="tpm">Disk encryption with TPM unlock</a>

Setup automatic TPM2 LUKS decryption (with at least PCR 7), keep the passphrase
as recovery key.

**Warning**: with `usbsas-hid` installed, keyboards don't work, so the
passphrase can't be entered at boot. Set up and test the TPM unlock before
installing `usbsas-hid`, and keep an SSH access.

### <a name="kernel">Kernel</a>

- Keep the kernel up to date: its USB host controller drivers and USB core
  still handle every device plugged (see the [threat
  model](./architecture.md#threatmodel)).
- **Disable module loading** after boot (`kernel.modules_disabled = 1` with
  sysctl, once every needed module is loaded, including `uinput`), or use a
  kernel without module support.
- Apply the usual **hardening sysctls** (the `kernel_sysctl` check of the
  [Security indicator](./configuration.md#graphicalinterface) verifies them).
  The `usbsas-server` package installs them in `/etc/sysctl.d/90-usbsas.conf`,
  read at boot:

  ```
  # hide kernel addresses and the kernel log from unprivileged users
  kernel.kptr_restrict = 2
  kernel.dmesg_restrict = 1
  # no BPF for unprivileged users
  kernel.unprivileged_bpf_disabled = 1
  # only root can trace processes (3: nobody, until the next reboot)
  kernel.yama.ptrace_scope = 2
  # no kexec: the running kernel can't be replaced without rebooting
  kernel.kexec_load_disabled = 1
  # no magic SysRq keys
  kernel.sysrq = 0
  ```

  The package doesn't apply them when it's installed: reboot, or run `sysctl
  --system`, and check them with `sysctl kernel.kptr_restrict
  kernel.dmesg_restrict ...`. `kexec_load_disabled` can't be set back to 0 until
  the next reboot. To change one of them, edit this file (the package keeps
  your changes) or override it in a file read after it, such as
  `/etc/sysctl.d/99-local.conf`. The BPF, kexec and SysRq
  sysctls don't exist if the kernel is built without these features, which is
  fine.

### <a name="dma">DMA protection</a>

A device with direct memory access (PCIe, Thunderbolt, some docks) can read
and modify the memory of the station, unless the IOMMU confines it. The `dma`
check of the Security indicator verifies that an IOMMU is enabled and that no
Thunderbolt controller accepts every device.

- Enable the IOMMU (**VT-d** on Intel, **AMD-Vi** / **IOMMU** on AMD) and, if
  available, the **kernel DMA protection** (or "pre-boot DMA protection") in
  the firmware.
- On Intel machines, add `intel_iommu=on` to the kernel command line (in the
  UKI if you use one), it's harmless if the kernel already enables it. Don't
  use `iommu=pt` (passthrough), which leaves devices unconfined; `iommu.strict=1`
  makes the IOMMU invalidate mappings immediately, at a small performance cost.
- Disable **Thunderbolt** in the firmware if it isn't needed. Otherwise, set
  its security level to `user` or `secure` (or `dponly` / `usbonly` if only
  displays or USB are used through it), never `none` ("no security" or "legacy
  mode" in some firmware).
- Check: `/sys/class/iommu` must not be empty, `cat
  /sys/bus/thunderbolt/devices/domain*/security` must not print `none`, and
  `/sys/bus/thunderbolt/devices/domain*/iommu_dma_protection` is `1` with the
  kernel DMA protection.

### <a name="filesystems">File systems</a>

**Temporary directories**: users and services can write in `/tmp`, `/var/tmp`
and `/dev/shm`, so nothing must be executed from them. Mount them with
`nodev,nosuid,noexec` (the `tmp_mounts` check verifies it):

- `/tmp` is a tmpfs on Debian 13, mounted by systemd without `noexec`. Add it
  with `systemctl edit tmp.mount`, repeating the default options shown by
  `systemctl cat tmp.mount` (`%` is written `%%` in units):

  ```
  [Mount]
  Options=mode=1777,strictatime,nosuid,nodev,noexec,size=50%%,nr_inodes=1m
  ```

  (or declare `/tmp` in `/etc/fstab`, which takes precedence: `tmpfs /tmp tmpfs
  mode=1777,nosuid,nodev,noexec,size=50% 0 0`).
- `/var/tmp` is on the root file system by default: give it its own partition
  mounted with these options, or bind mount it on itself in `/etc/fstab`:
  `/var/tmp /var/tmp none bind,nodev,nosuid,noexec 0 0`.
- `/dev/shm` is mounted by systemd early at boot, a line in `/etc/fstab`
  changes its options: `tmpfs /dev/shm tmpfs nodev,nosuid,noexec 0 0`.

Check with `findmnt -o TARGET,OPTIONS /tmp /var/tmp /dev/shm` after a reboot,
then check that updates still install: a few package scripts execute files
from `/tmp`.

**Read-only root file system**: with the root file system mounted read only,
an attacker who gained a foothold can't modify the system to stay on the
station (the `readonly_root` check verifies it). It takes more work:

- Put what must stay writable on other partitions or in memory: `/var` (logs,
  `/var/lib/usbsas`, apt) on its own partition (choose this layout when
  [installing Debian](#os)), `/tmp` in memory, `/home` if the accounts need it.
- Mount the root file system with `ro` in `/etc/fstab` (`/dev/mapper/... / ext4
  ro,errors=remount-ro 0 1`, the kernel command line keeps its default `ro`).
- Check that nothing writes in `/etc` while the station runs: with DHCP, make
  `/etc/resolv.conf` a link to a file of `/run` (systemd-resolved), and look for
  "Read-only file system" errors in the journal after a reboot and a few
  transfers.
- Remount it read-write for updates. With apt, a file of `/etc/apt/apt.conf.d/`
  can do it around each installation:

  ```
  DPkg::Pre-Invoke { "mount -o remount,rw /"; };
  DPkg::Post-Invoke { "mount -o remount,ro / || true"; };
  ```

  The remount to read only fails while updated files are still open, reboot
  after updates.

### <a name="accounts">Accounts and access</a>

- Users only have access to the usbsas interface: no other session, no login
  prompt on the consoles (mask the `getty@` services of every tty, the
  `usbsas-kiosk` package already masks tty2's), keyboards disabled by
  `usbsas-hid`.
- Each usbsas component runs as its own unprivileged user (`usbsas`,
  `usbsas-client`, `usbsas-hid`); don't add them to other groups nor give them
  sudo rights.
- Lock the root account and restrict administrators: if the station must be
  administered remotely, use SSH with keys only, from the administration
  network only, with no password authentication and no root login. Otherwise,
  remove the SSH server.
- Remove what isn't needed: compilers, debugging tools, unused services.
- Mount the temporary directories with `nodev,nosuid,noexec`, and if possible
  the root file system read only (see [File systems](#filesystems)).

### <a name="network">Network</a>

If the station has network destinations, a network source or a remote
analyzer, it's connected to a network: limit what it can reach.

- Firewall (nftables): no incoming connection except SSH from the
  administration network; outgoing connections only to the analyzer, the
  remote servers, and the needed infrastructure (DNS, NTP, Kerberos KDC, update
  mirror, log server).
- Only trust your own certificate authority, see [certificates](./pki.md).
- If the station doesn't need the network, don't connect it.

<a name="wireless">**Wi-Fi and Bluetooth**</a>: the station mustn't be
reachable without a cable. The `wireless` check of the Security indicator
fails as long as a Wi-Fi interface or a Bluetooth adapter exists: turning the
radio off (`rfkill`, NetworkManager) isn't enough.

- Disable them in the firmware, or remove the card if it's removable.
- Otherwise, the `usbsas-server` package prevents their kernel modules from
  loading (`cfg80211`, on which every Wi-Fi driver depends, and `bluetooth`,
  see [Kernel modules](#modules)): reboot after installing it.

- Check that `ls -d /sys/class/net/*/wireless /sys/class/bluetooth/*` doesn't
  list anything.

The `net/<interface>` checks verify the opposite for the interfaces the station
needs: that they are up and have an address.

### <a name="updates">Updates and logs</a>

- Install **security updates** regularly, for Debian and for usbsas, for
  instance with `unattended-upgrades` or your configuration management.
- **Synchronize the clock** (NTP), so that logs and reports have meaningful
  timestamps and certificates are checked against the right time.
- **Centralize the logs**: forward the journal (with `systemd-journal-upload`,
  rsyslog...) to a log server. At the `info` level, usbsas logs the users' actions
  in the interface and each transferred file (see
  [logs](./configuration.md#services) for the list); the
  `log-json` build feature eases their processing.
- Keep the **transfer reports** (`[report] write_local`, enabled by default in
  `/var/lib/usbsas/reports`) and collect them as well.
- Monitor the station: crashes of usbsas processes (killed by seccomp, for
  instance) can be the sign of an attack and are worth looking at.
