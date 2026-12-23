# usbsas kiosk deployment

This documentation describes how to deploy a usbsas kiosk (or "sheep dip")
station: a dedicated machine that boots directly to the usbsas interface, on
which users can't do anything else than transferring files between USB devices.

usbsas only protects the station against what comes through the USB ports
(see the [threat model](./architecture.md#threatmodel)). The rest of the
system has to be hardened as well.

Following this documentation should result in a reasonably secure usbsas kiosk,
but don't follow it blindly: adapt it to your needs, your hardware and your
threat model.

* [Overview](#overview)
* [Hardware and firmware](#hardware)
* [Operating system installation](#os)
* [System hardening](#hardening)
    * [Secure boot](#secureboot)
    * [Disk encryption with TPM unlock](#tpm)
    * [Kernel](#kernel)
    * [DMA protection](#dma)
    * [File systems](#filesystems)
    * [Accounts and access](#accounts)
    * [Network](#network)
    * [Updates and logs](#updates)
* [usbsas installation](#installation)
* [Kernel modules](#modules)
* [USB allow-list](#usbauth)
* [usbsas configuration](#configuration)
* [Locking the station](#lock)

## <a name="overview">Overview</a>

A secure station combines several layers, each one covered below:

| Layer | Goal | Means |
|-------|------|-------|
| Hardware and firmware | Nobody can boot something else or tamper with the machine | Firmware password, boot order locked, unused interfaces disabled, physical protection |
| Boot chain | Only the expected system boots | UEFI Secure Boot with your own keys, signed unified kernel image |
| Storage | The disk can't be read or modified offline | Full disk encryption, unlocked automatically by the TPM only if the boot chain is the expected one |
| Kernel | Devices are handled by usbsas, not by the kernel | Mass storage, file system and HID modules disabled, kernel hardening |
| usbsas | Untrusted devices are handled in sandboxed processes | usbsas packages, configuration |
| System | Users are confined to the interface | Kiosk session, no local login, restricted remote administration, firewall |
| Operations | The station stays up to date and transfers are traceable | Security updates, central logs, reports |

**Follow this documentation in order**: the system is installed and hardened
first, then usbsas. Installing `usbsas-hid` will disable the keyboard, do it
last and keep another mean of administration (see [Locking the station](#lock)).

## <a name="hardware">Hardware and firmware</a>

- Use a **dedicated machine**, used for nothing else.
- Set a **firmware (UEFI) administrator password**, so the settings below can't
  be changed.
- **Only boot from the internal disk**: disable boot from USB, optical drives
  and the network (PXE).
- **Disable what isn't needed**: Wi-Fi, Bluetooth, camera, microphone, memory
  card readers, unused USB controllers and ports (see [Wi-Fi and
  Bluetooth](#wireless) for what to do if the firmware can't).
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

Install a minimal **Debian 13 (trixie)**, booting the installer in **UEFI** mode
(needed for Secure Boot) and choosing **"Expert install"** in its "Advanced
options" menu.

1. **Partitioning**: choose "Manual", and create only two partitions on the disk:

   | Partition | Size | Use as |
   |-----------|------|--------|
   | `/dev/sda1` | 1 GB | EFI System Partition |
   | `/dev/sda2` | the rest | physical volume for encryption |

   - In "Configure encrypted volumes", activate `/dev/sda2`. The passphrase
     chosen here becomes the recovery key once the [TPM unlock](#tpm) is set up.
   - Use the resulting encrypted volume as "physical volume for LVM", and in
     "Configure the Logical Volume Manager", create a volume group with (at
     least) these logical volumes:

     | Logical volume | Size | Mount point | Mount options |
     |----------------|------|-------------|---------------|
     | `root` | 10 GB | `/` | |
     | `var` | 10 GB | `/var` | `nodev`, `nosuid` |
     | `usbsas` | the rest | `/var/lib/usbsas` (choose "Enter manually") | `nodev`, `nosuid`, `noexec` |

   - `/var` must be separate, as the root file system will be mounted [read
     only](#filesystems) later, while logs and apt need to write in `/var`.
   - `/var/lib/usbsas` contains the working files of usbsas (see below) and the
     transfer reports. On its own volume, a large transfer can't fill `/var` and
     prevent the system from writing its logs, and nothing can be executed from
     the users' files.
   - Don't create a `/boot` partition: the kernels stay on the encrypted disk, and
     the images to boot are on the EFI system partition. Answer **yes** to
     "Configure encryption without separate /boot?".
   - If you need swap, make it a logical volume too, never an unencrypted
     partition.
2. **Software selection**: no desktop environment and no other services than the
   ones needed (only "SSH server" if the station is administered remotely, see
   [Accounts and access](#accounts)).
3. **Boot loader**: in the main menu of the installer, choose "Install the
   systemd-boot boot loader" and **not GRUB**, which can't boot this layout.
   systemd-boot is only used until the station boots its own signed image (see
   [Secure boot](#secureboot)).

## <a name="hardening">System hardening</a>

Except for [Secure boot](#secureboot) and the [TPM unlock](#tpm), detailed step
by step, this section describes what should be done, more than how: details
depend on the hardware and on your policies. Hardening guides like the [ANSSI
configuration recommendations for GNU/Linux systems](https://messervices.cyber.gouv.fr/guides/recommandations-de-securite-relatives-un-systeme-gnulinux)
or the [Kernel Self Protection Project](https://kspp.github.io/) give more
details.

### <a name="secureboot">Secure boot</a>

UEFI Secure Boot ensures that only signed bootloaders and kernels are
executed, so the station can't be made to boot a modified system.

#### 1. Install the tools

`dracut` replaces `initramfs-tools`, which can't unlock a disk with the TPM.
Configure it first: without `hostonly`, it ignores `/etc/crypttab` and the files
of `/etc/modprobe.d`, including the ones of usbsas.

```shell
# mkdir -p /etc/dracut.conf.d
# echo 'hostonly="yes"' > /etc/dracut.conf.d/usbsas.conf
# apt install dracut systemd-cryptsetup tpm2-tools systemd-ukify systemd-boot-efi \
              sbsigntool efitools efibootmgr openssl
```

In `/etc/crypttab`, add `tpm2-device=auto` and `x-initrd.attach` to the options
of the encrypted partition. The passphrase is asked as long as the TPM isn't
[set up](#tpm):

```
sda2_crypt UUID=<uuid> none luks,discard,tpm2-device=auto,x-initrd.attach
```

Complete the kernel command line in `/etc/kernel/cmdline`, on one line. The
installer wrote the `root=` option there, keep it:

```
root=UUID=<uuid of the root file system> ro quiet rd.shell=0 rd.emergency=reboot
```

`rd.shell=0 rd.emergency=reboot` are important: without them, a boot failure,
which is easy to cause, can open a root shell in the initramfs, where the TPM
gives the disk key.

#### 2. Create the keys

Describe how images are signed in `/etc/kernel/uki.conf`:

```
[UKI]
Cmdline=@/etc/kernel/cmdline
SecureBootPrivateKey=/etc/secureboot/db.key
SecureBootCertificate=/etc/secureboot/db.crt
PCRBanks=sha256

[PCRSignature:initrd]
PCRPrivateKey=/etc/secureboot/pcr.key
PCRPublicKey=/etc/secureboot/pcr.pub
Phases=enter-initrd
```

- `db` signs the images the firmware accepts to boot,
- `pcr` signs the measurements of the images the TPM accepts to unlock the disk
  for (see [below](#tpm)).

`ukify` creates these two keys. The two others, `PK` (platform key) and `KEK`
(key exchange key), authorize changes of the keys enrolled in the firmware and
are created with `openssl`:

```shell
# mkdir -m 700 /etc/secureboot && cd /etc/secureboot
# ukify genkey --config=/etc/kernel/uki.conf
# for k in PK KEK; do
    openssl req -new -x509 -newkey rsa:2048 -nodes -sha256 -days 3650 \
        -subj "/CN=usbsas station $k/" -keyout $k.key -out $k.crt
  done
```

Convert the certificates to the format of the firmware, `PK` and `KEK` being
signed with `PK`, and `db` with `KEK`:

```shell
# guid=$(cat /proc/sys/kernel/random/uuid)
# for k in PK KEK db; do cert-to-efi-sig-list -g $guid $k.crt $k.esl; done
# sign-efi-sig-list -g $guid -k PK.key -c PK.crt PK PK.esl PK.auth
# sign-efi-sig-list -g $guid -k PK.key -c PK.crt KEK KEK.esl KEK.auth
# sign-efi-sig-list -g $guid -k KEK.key -c KEK.crt db db.esl db.auth
```

`db.key` and `pcr.key` stay on the station, which signs its own kernel updates:
they're protected by the disk encryption, but not against an attacker who is
root on the running station. Use different keys for each station. To keep them
off the stations, build and sign the images on another machine.

#### 3. Build the unified kernel images

Debian maintains links to the latest kernel and its initramfs (`/vmlinuz`,
`/initrd.img`) and to the previous ones (`/vmlinuz.old`, `/initrd.img.old`, the
same files if only one kernel is installed). Build an image of each, the second
one being a fallback if a kernel update doesn't boot:

<a name="rebuilduki"></a>

```shell
# mkdir -p /boot/efi/EFI/Linux
# for v in $(linux-version list); do dracut --force /boot/initrd.img-$v $v; done
# ukify build --config=/etc/kernel/uki.conf --linux=/vmlinuz --initrd=/initrd.img \
      --output=/boot/efi/EFI/Linux/usbsas.efi
# ukify build --config=/etc/kernel/uki.conf --linux=/vmlinuz.old --initrd=/initrd.img.old \
      --output=/boot/efi/EFI/Linux/usbsas-old.efi
```

Check them with `sbverify --cert /etc/secureboot/db.crt <image>` and `ukify
inspect <image>`, and check with `df -h /boot/efi` that the ESP has some room
left, as images grow with updates.

Add them to the boot entries of the firmware. The last one created is the first
to boot:

```shell
# efibootmgr --create --disk /dev/sda --part 1 --label "usbsas (old)" \
             --loader '\EFI\Linux\usbsas-old.efi'
# efibootmgr --create --disk /dev/sda --part 1 --label "usbsas" \
             --loader '\EFI\Linux\usbsas.efi'
```

The file names don't change with the kernel version, so these entries remain
valid after updates. Have apt build the images after each installation or
update, with a file `/etc/apt/apt.conf.d/90uki`:

```
DPkg::Post-Invoke {
  "ukify build --config=/etc/kernel/uki.conf --linux=/vmlinuz --initrd=/initrd.img --output=/boot/efi/EFI/Linux/usbsas.efi";
  "ukify build --config=/etc/kernel/uki.conf --linux=/vmlinuz.old --initrd=/initrd.img.old --output=/boot/efi/EFI/Linux/usbsas-old.efi";
};
```

If you change `/etc/kernel/cmdline`, `/etc/crypttab`, `/etc/dracut.conf.d` or
`/etc/modprobe.d` yourself, or install a package with `dpkg` instead of `apt`,
**rebuild the images** with the `dracut` and `ukify` commands above: the changes
have no effect at boot otherwise.

#### 4. Enroll the new keys

1. In the firmware setup, disable Secure Boot and delete its keys ("Clear
   Secure Boot keys", "Reset to setup mode"...). The station must boot with the
   "usbsas" entry: check that `cat /proc/cmdline` prints the content of
   `/etc/kernel/cmdline`. If it doesn't boot, choose the "Debian" or "Linux
   Boot Manager" entry (systemd-boot) in the boot menu of the firmware and fix the
   image.
2. Check that the firmware is in setup mode: `efi-readvar -v PK` must print
   `Variable PK has no entries`.
3. Enroll the keys, `PK` last since it ends the setup mode:

   ```shell
   # cd /etc/secureboot
   # efi-updatevar -f db.auth db
   # efi-updatevar -f KEK.auth KEK
   # efi-updatevar -f PK.auth PK
   ```
4. Reboot, enable Secure Boot in the firmware setup if it isn't already, and set
   the firmware administrator password.
5. Move `PK.key` and `KEK.key` to an offline storage: they're only needed to
   change the enrolled keys.

Check the result:

```shell
# od -An -tu1 -j4 /sys/firmware/efi/efivars/SecureBoot-*   # 1: enabled
# od -An -tu1 -j4 /sys/firmware/efi/efivars/SetupMode-*    # 0: keys enrolled
# efi-readvar                                              # only your certificates in PK, KEK and db
# cat /sys/kernel/security/lockdown                        # none [integrity] confidentiality
```

With Secure Boot, the Debian kernel enables its **lockdown** mode, which, among
other things, prevents root from modifying the running kernel. With a custom
kernel, add `lockdown=integrity` to the command line and sign its modules.

#### 5. Remove systemd-boot

The boot loader set up by the installer isn't signed with your keys, so it can't
boot anymore. Remove it, with its files on the ESP and its boot entries:

```shell
# apt purge systemd-boot shim-signed
# efibootmgr
# ls /boot/efi/EFI /boot/efi/EFI/Linux
```

`efibootmgr` must still list the two "usbsas" entries, first in `BootOrder`, and
`usbsas.efi` and `usbsas-old.efi` must still be in `EFI/Linux`. Delete the
remaining "Debian" or "Linux Boot Manager" entries, if any, with `efibootmgr -b
<number> -B`. Then reboot to check that the station still starts.

### <a name="tpm">Disk encryption with TPM unlock</a>

The disk is encrypted with LUKS, and its key is sealed by the TPM, which only
gives it back if the station booted as expected. The station thus starts without
a passphrase, but the disk can't be read in another machine or from another
system. The key is bound to:

- **PCR 7**: the state of Secure Boot and its keys. Disabling Secure Boot or
  changing its keys prevents the unlock.
- **PCR 11**, through a policy signed with the `pcr` key: the image must be
  signed with this key, and the station still in the initramfs
  (`Phases=enter-initrd`). Once the system has started, the TPM doesn't give
  the key anymore, even to root or to a system put in place of the encrypted
  partition. As the policy is signed, kernel updates don't require a new
  enrollment.

**Don't use PCR 7 alone with Debian's default boot chain** (shim and GRUB or
systemd-boot): it doesn't cover the initramfs nor the command line, which could
be modified to get the key. Follow [Secure boot](#secureboot) first.

#### 1. Enroll the TPM

Secure Boot must be enabled with its final keys, and the station booted with the
signed image. Check that the TPM is detected and that the partition uses LUKS 2
(the default of the Debian installer):

```shell
# systemd-cryptenroll --tpm2-device=list
# cryptsetup luksDump /dev/sda2 | grep Version
```

Enroll it. The passphrase of the disk is asked:

```shell
# rm -f /run/systemd/tpm2-pcr-signature.json
# systemd-cryptenroll --wipe-slot=tpm2 --tpm2-device=auto --tpm2-pcrs=7 \
      --tpm2-public-key=/etc/secureboot/pcr.pub --tpm2-public-key-pcrs=11 /dev/sda2
```

The first command deletes a temporary file, created again at each boot. With it,
`systemd-cryptenroll` would try to unlock the disk right away and fail, as this
is only allowed in the initramfs.

`systemd-cryptenroll /dev/sda2` must now list a `password` and a `tpm2` slot.
**Keep the passphrase**: it's the only way to recover the disk if the TPM
refuses to unlock it. It must be strong, different for each station, and stored
in a safe place.

#### 2. Test it

While a keyboard still works:

1. Reboot: the station must start without asking the passphrase.
2. Disable Secure Boot in the firmware setup and reboot: the passphrase **must**
   be asked. If it isn't, the key isn't bound to the boot chain.
3. Enable Secure Boot again and reboot: the passphrase must not be asked.
4. [Rebuild the images](#rebuilduki) and reboot: the new one must unlock the disk
   too. Also try the "usbsas (old)" entry.

#### <a name="recovery">3. Maintenance and recovery</a>

The TPM must be enrolled again (same commands, `--wipe-slot=tpm2` removes the
former enrollment) if the Secure Boot keys, the `pcr` key, the TPM or the
motherboard change. A firmware update can also reset the Secure Boot settings or
clear the TPM.

**Warning**: once the station is [locked](#lock), keyboards don't work, so the
passphrase can't be entered at boot. Before such an operation, put keyboards
back: move `/etc/modprobe.d/hid.conf` to `/root`, remove
`usbcore.authorized_default=0` from `/etc/kernel/cmdline` if the [USB
allow-list](#usbauth) is enabled (the initramfs doesn't authorize USB devices,
keyboards included) and [rebuild the images](#rebuilduki). Once the operation is
done and the TPM enrolled again, put the file and the option back, rebuild the
images and reboot.

If the station is already stuck at the passphrase prompt, or can't be
administered anymore:

1. In the firmware setup (where keyboards still work), disable Secure Boot and
   allow booting from USB, then start the rescue mode of the Debian installer.
2. Unlock the disk with the passphrase, open a shell in the root file system,
   mount `/boot/efi` if needed, and put keyboards back as above (`hid.conf` and
   the USB allow-list). Without SSH
   access, also get a console back: `systemctl disable usbsas-client.service` and
   `systemctl unmask getty@tty1.service autovt@tty1.service`.
3. Restore the firmware settings (Secure Boot with your keys, no USB boot), boot
   with the passphrase, enroll the TPM again, put `hid.conf` and
   `usbcore.authorized_default=0` back, then [lock the station](#lock) again.

Limits to keep in mind:

- The disk is unlocked as soon as the station is powered on: the encryption
  doesn't protect a running station, hence the rest of the hardening.
- Images signed in the past are still accepted, including those with a
  vulnerable kernel. To revoke them, change the `db` and `pcr` keys and enroll
  the TPM again.
- The TPM checks the boot chain, not the content of the disk. Someone with
  access to the disk can't read it, but could replace its partitions to boot a
  fake system with the signed image.

### <a name="kernel">Kernel</a>

- Keep the kernel up to date: its USB host controller drivers and USB core
  still handle every device plugged (see the [threat
  model](./architecture.md#threatmodel)). Once usbsas is installed, enable the
  [USB allow-list](#usbauth).
- **Disable module loading** once the station has booted, with [a
  service](#modulelock), or use a kernel without module support. Do it when
  [locking the station](#lock).

- Apply the usual **hardening sysctls** The `usbsas-server` package, installed
  [later](#installation), puts them in `/etc/sysctl.d/90-usbsas.conf`, read at
  boot:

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

### <a name="dma">DMA protection</a>

A device with direct memory access (PCIe, Thunderbolt, some docks) can read
and modify the memory of the station, unless the IOMMU confines it.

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
`nodev,nosuid,noexec`:

- `/tmp` is a tmpfs on Debian 13, mounted by systemd without `noexec`. Add it
  with `systemctl edit tmp.mount`, repeating the default options shown by
  `systemctl cat tmp.mount` (`%` is written `%%` in units):

  ```
  [Mount]
  Options=mode=1777,strictatime,nosuid,nodev,noexec,size=50%%,nr_inodes=1m
  ```

  (or declare `/tmp` in `/etc/fstab`, which takes precedence: `tmpfs /tmp tmpfs
  mode=1777,nosuid,nodev,noexec,size=50% 0 0`).
- `/var/tmp` is on the `/var` file system: give it its own volume mounted with these
  options, or bind mount it on itself in `/etc/fstab`:
  `/var/tmp /var/tmp none bind,nodev,nosuid,noexec 0 0`.
- `/dev/shm` is mounted by systemd early at boot, a line in `/etc/fstab`
  changes its options: `tmpfs /dev/shm tmpfs nodev,nosuid,noexec 0 0`.

**Read-only root file system**: with the root file system mounted read only,
an attacker who gained a foothold can't modify the system to stay on the
station (the `readonly_root` check verifies it). It takes more work. Prepare it
now, but only switch to read only when [locking the station](#lock), as the next
sections still modify `/etc`:

- Put what must stay writable on other partitions or in memory: `/var` (logs,
  apt) and `/var/lib/usbsas` on their own volumes, created when [installing
  Debian](#os), `/tmp` in memory, `/home` if the accounts need it.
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
  prompt on the consoles, keyboards disabled by `usbsas-hid`. This is done when
  [locking the station](#lock).
- Each usbsas component runs as its own unprivileged user (`usbsas`,
  `usbsas-client`, `usbsas-hid`); don't add them to other groups nor give them
  sudo rights.
- Lock the root account and restrict administrators: if the station must be
  administered remotely, use SSH with keys only, from the administration
  network only, with no password authentication and no root login. Otherwise,
  remove the SSH server.
- Remove what isn't needed: compilers, debugging tools, unused services.

### <a name="network">Network</a>

If the station has network destinations, a network source or a remote
analyzer, it's connected to a network: limit what it can reach.

- Firewall (nftables): no incoming connection except SSH from the
  administration network; outgoing connections only to the analyzer, the
  remote servers, and the needed infrastructure (DNS, NTP, Kerberos KDC, update
  mirror, log server).
  Note that the sandbox of the usbsas network processes only restricts TCP
  ports, neither UDP (recent kernel version required) nor the destination
  addresses: filter them for the `usbsas` user (`meta skuid "usbsas"` in the
  output chain).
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

### <a name="updates">Updates and logs</a>

- Install **security updates** regularly, for Debian and for usbsas.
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
It also installs the udev rule and the script of the [USB allow-list](#usbauth),
which do nothing until it is enabled on the kernel command line.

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
  `usbmouse`, `mousedev`, `psmouse`, `atkbd`, `i8042`). Debian builds `atkbd`
  and `i8042` into the kernel, so they also need
  `initcall_blacklist=atkbd_init,i8042_init` on the kernel command line, see
  [Locking the station](#lock).

Installing it is recommended. Without it, the kernel drivers handle mice and
keyboards, so a malicious device pretending to be a keyboard could type
commands.

**Warning**: once `usbsas-hid` is installed, keyboards no longer work after a
reboot, on the console as well (the kernel keyboard drivers are disabled,
including in the initramfs, where the disk passphrase is typed). Install it last,
see [Locking the station](#lock).

#### <a name="debanalyzer">usbsas-analyzer-server</a>

The **demo** analyzer server (ClamAV), see
[configuration](./configuration.md#remote). It isn't meant for production: a
production station should use a dedicated analysis platform, on another
machine.

#### usbsas-tools

The [administration tools](./configuration.md#tools). They aren't needed on a
production station.

### Installation

Install the server and the interface. `usbsas-hid` is installed
[at the end](#lock), once everything else works:

```shell
$ sudo apt install ./usbsas-server_X.Y.Z-1_amd64.deb \
                   ./usbsas-kiosk_X.Y.Z-1_amd64.deb
```

Don't reboot before reading the next section: the drivers blocked by
`usbsas-server` include USB network adapters, which the station may need.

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
at boot either (when they're installed or purged, and on upgrades if these files
changed). If the station needs one of them, for instance a USB Ethernet
adapter or a USB-C dock (`r8152`, `usbnet`), remove its line from
`/etc/modprobe.d/usbsas.conf` (the package keeps your changes) and run
`update-initramfs -u`, or [rebuild the images](#rebuilduki) if the station boots
a unified kernel image.

Block the other modules the station doesn't need the same way, in a file of
`/etc/modprobe.d/`, for instance the file systems it doesn't use: `vfat`,
`exfat`, `ntfs3`, `hfsplus`, `udf`, `isofs`... (usbsas never mounts file
systems). Keep `vfat` if the EFI system partition is mounted, which is needed to
update a [unified kernel image](#secureboot).

A **custom kernel** built without these drivers, or without loadable module
support, is even better. Otherwise, once the system has booted, module loading
can be disabled altogether, see below.

### <a name="modulelock">Disabling module loading</a>

Setting `kernel.modules_disabled` to `1` prevents any module from being loaded
or unloaded until the next reboot. Don't set it in `/etc/sysctl.d`: it would be
applied before the needed modules are loaded. Use a service instead, which waits
for usbsas to be running. Create
`/etc/systemd/system/usbsas-lock-modules.service`:

```ini
[Unit]
Description=Disable kernel module loading once usbsas is running
After=usbsas-server.service usbsas-client.service hid-dealer.service
After=multi-user.target graphical.target
StartLimitIntervalSec=0

[Service]
Type=oneshot
RemainAfterExit=yes
# The server listens and the interface is displayed
ExecStartPre=/usr/bin/test -S /run/usbsas/usbsas.sock
ExecStartPre=/usr/bin/pgrep -u usbsas-client -x usbsas-client
# hid-dealer is running, if usbsas-hid is installed and enabled
ExecStartPre=/bin/sh -c '! systemctl -q is-enabled hid-dealer.service || systemctl -q is-active hid-dealer.service'
# The drivers of the devices found at boot are loaded
ExecStartPre=/usr/bin/udevadm settle
# Mice and touch screens may not be plugged yet
ExecStartPre=/usr/sbin/modprobe -a evdev uinput
ExecStart=/usr/sbin/sysctl -w kernel.modules_disabled=1
Restart=on-failure
RestartSec=5s

[Install]
WantedBy=graphical.target
```

- If a step fails, modules aren't locked and the service tries again 5 seconds
  later. It doesn't start the usbsas services itself: modules stay unlocked if
  they're disabled for maintenance.
- `evdev` is needed in every case, `uinput` by `usbsas-hid`
- Anything needing another module afterwards fails until the next reboot. Add the
  ones the station needs later to the `modprobe` line, for instance `vfat` if
  `/boot/efi` is mounted on demand.

Enable it when [locking the station](#lock).

## <a name="usbauth">USB allow-list</a>

Blocking modules is a block-list: the kernel still configures every USB device
plugged, and any USB driver available (built in the kernel, already loaded, or
missing from the lists above) can bind to it. The kernel's [USB
authorization](https://docs.kernel.org/usb/authorization.html) turns this into an
allow-list:

- with `usbcore.authorized_default=0` on the kernel command line, a device
  plugged is enumerated (its descriptors are read) but not configured: it has
  no interface, no driver can bind to it, nothing can use it,
- the `usbsas-server` package installs a udev rule,
  `/etc/udev/rules.d/70-usbsas-authorize.rules`, which runs
  `/usr/libexec/usbsas-usb-authorize` for each device plugged. The script only
  authorizes the devices having a USB mass storage (SCSI or ATAPI, bulk-only
  transport), HID or hub interface, and only these interfaces: the kernel
  creates the others unauthorized (`interface_authorized_default` is set to 0
  on every bus), so a device which is a USB drive and a network adapter at the
  same time only gets its USB drive enabled. It's done before usbsas and
  `hid-dealer` are told about the device. Refused devices and interfaces are
  logged (`journalctl -t usbsas-usb-authorize`).

The allow-list doesn't reduce what the kernel parses when a device is plugged
(its descriptors), but no class driver ever sees a device that isn't
explicitly allowed, which also covers the drivers [module
loading](#kernel) can't block (built in, or loaded before it's disabled).
Internal USB devices (webcam, fingerprint reader, Bluetooth, internal keyboard
of laptops) are refused as well, which is usually what a station wants.

To enable it, once `usbsas-server` is installed, add the option to
`/etc/kernel/cmdline`:

```
root=UUID=<uuid> ro quiet rd.shell=0 rd.emergency=reboot usbcore.authorized_default=0
```

Then [rebuild the images](#rebuilduki) and reboot. Without a unified kernel
image, add it to the command line of the boot loader, which must then be locked
with a password: whoever can remove the option disables the allow-list. Check
that:

- `cat /sys/module/usbcore/parameters/authorized_default` prints `0`, and
  `cat /sys/bus/usb/devices/usb*/interface_authorized_default` only `0`,
- a USB drive, a mouse and a keyboard work (the keyboard until `usbsas-hid` is
  installed), through a hub too,
- another kind of device (USB network adapter, webcam) shows `0` in the
  `authorized` file of its directory in `/sys/bus/usb/devices` (find it with
  `usbsas-devmonitor` or `lsusb -t`), and appears in `journalctl -t
  usbsas-usb-authorize`.

The `usb_authorization` check of the [health
indicator](./configuration.md#graphicalinterface) verifies that it is enabled.

**Restricting to ports**: devices can also be refused outside of some ports,
before the kernel configures them. Kernel device names are the port paths of
[`[usb_port_accesses]`](./configuration.md#usbport): `3-1` is `[3, 1]`, `5-2.3`
is `[5, 2, 3]`. Add a `KERNEL` match to the rule (the file is kept on
upgrades), keeping the root hubs (`usb*`) and the hubs between the ports and the
station, internal ones included (`5-2` here):

```
ACTION=="add", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", KERNEL=="usb*|3-1|5-2|5-2.3", RUN+="/usr/libexec/usbsas-usb-authorize %k"
```

Then run `udevadm control --reload`. An external hub plugged in an allowed port
is then refused, and so are the devices behind it.

**If the station needs another USB device** (a USB Ethernet adapter, a USB-C
dock), authorize it with an additional rule, as precise as possible (port,
vendor and product ids), doing what `usbsas-usb-authorize` does: write `1` to
the `authorized` attribute of the device, then to the ones of the interfaces it
needs, and write their names to `/sys/bus/usb/drivers_probe` so that the kernel
binds their driver. Remove the driver from the [blocked modules](#modules) too.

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
  ports (`[usb_port_accesses]`, use `usbsas-devmonitor` from the `usbsas-tools`
  package to find their paths).
- **User identification**: if needed, replace the placeholder identifier with
  one that identifies users (see [User
  identification](./configuration.md#identifier)).
- **Reports**: write them on the destination and locally (`[report]`) for
  traceability.
- **Filters** and **maximum depth**: adjust them to your needs.
- **Security indicator**: enable it (`[health]`) to check the hardening of the
  station from the interface (see [Graphical
  interface](./configuration.md#graphicalinterface)).
- **Commands**: the `[command]` and `[post_copy]` commands aren't sandboxed,
  only use trusted programs that handle untrusted files safely.

usbsas processes fail instead of running without their landlock rules: the
kernel must support landlock ABI 4 (Linux 6.7, the trixie kernel does) and
have it enabled (check that `landlock` is listed in
`/sys/kernel/security/lsm`). The `landlock` check of the [health
indicator](./configuration.md#graphicalinterface) shows whether the kernel
supports what the sandbox needs.

Reboot to apply the module and sysctl configuration of the packages, then start
the services, **without enabling them yet**:

```shell
$ sudo systemctl start usbsas-server.service usbsas-client.service
```

The interface replaces the console, and doesn't allow switching to another one.
To fix the configuration, use SSH, or restart the station: it boots to the
console as long as the services aren't enabled. Test transfers to every
destination before going further.

## <a name="lock">Locking the station</a>

After these last steps, the station can't be administered locally anymore. Check
first that:

- the disk is unlocked by the TPM, without typing the passphrase (see
  [Disk encryption with TPM unlock](#tpm)): otherwise the station won't start,
- the passphrase and the firmware password are stored in a safe place,
- the SSH access works after a reboot, if the station is administered remotely.
  Without SSH, any later change requires the [recovery procedure](#recovery).

Then:

1. Install `usbsas-hid` and enable the services:

   ```shell
   $ sudo apt install ./usbsas-hid_X.Y.Z-1_amd64.deb
   $ sudo systemctl enable usbsas-server.service usbsas-client.service hid-dealer.service
   ```

   Debian builds the `atkbd` keyboard driver and the `i8042` controller driver
   (PS/2 ports, and the keyboard and touchpad of most laptops) into the kernel,
   so modprobe can't block them: also add
   `initcall_blacklist=atkbd_init,i8042_init` to the kernel command line
   (`/etc/kernel/cmdline`). On a laptop, this disables the built-in keyboard
   and touchpad: use a USB mouse or the touch screen.

   This guide is for Debian's kernel. With another kernel, check that the
   modules the packages block (see [Kernel modules](#modules)), the USB storage
   and HID drivers in particular, aren't built in: this must print nothing.

   ```shell
   $ grep -E 'drivers/(usb/storage|hid)/' /lib/modules/$(uname -r)/modules.builtin
   ```

   Otherwise, block them with `initcall_blacklist=` too. To find their initcall
   names, boot once with `initcall_debug` on the kernel command line, then look
   for them in `sudo dmesg | grep calling`.

2. If the station boots a unified kernel image, [rebuild the
   images](#rebuilduki): apt only updates the initramfs of the latest kernel, the
   old image would still accept keyboards.
3. Disable the login prompts of the consoles (`usbsas-kiosk` already masks
   tty2's):

   ```shell
   $ sudo systemctl mask getty@tty{1,3,4,5,6}.service autovt@tty{1,3,4,5,6}.service
   ```

4. Create the service [disabling module loading](#modulelock), and enable it:

   ```shell
   $ sudo systemctl enable usbsas-lock-modules.service
   ```

5. Switch the root file system to [read only](#filesystems), if you chose to.
6. Reboot, and check that:
   - the station boots to the interface without any input,
   - the mouse or the touch screen works, and a keyboard doesn't, including when
     they're plugged after the station has started,
   - `cat /proc/sys/kernel/modules_disabled` prints `1` (otherwise, see
     `journalctl -u usbsas-lock-modules`),
   - a transfer works,
   - the checks of the Security indicator (bottom of the GUI) pass.
