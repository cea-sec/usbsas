# usbsas-hid

Minimal user space HID driver, to protect a kiosk against BadUSB devices.

The kernel HID drivers are disabled (`assets/hid.conf`). Instead:

- `hid-dealer` monitors udev and starts a `hid-user` process for each HID
  device plugged, on an allowed port if `ports_hid` is set in
  `[usb_port_accesses]`. It stops it when the device is unplugged. At most 3
  `hid-user` run at a time: further HID devices are ignored (and logged) until
  one is unplugged.
- `hid-user` opens the device with libusb, parses its HID report descriptor and
  replays the reports of mice and touch screens on a virtual `uinput` device.
  Only pointer motion and left click are forwarded: **keystrokes are never
  handled**, so a malicious device pretending to be a keyboard can't type
  anything.

Left click is enough to use the usbsas client.

## Sandbox

- `hid-dealer`: landlock, read only access to the configuration, `/sys`, `/proc`,
  `/run/udev` and the executables, read / write access to `/dev/bus/usb` and
  `/dev/uinput`.
- `hid-user`: seccomp once the device and `/dev/uinput` are opened, before the
  HID report descriptor is read: it can only use the device with libusb, set
  up a pointer on uinput (the filter checks the event types, buttons, axes and
  properties declared, keyboard keys aren't allowed) and write its events. A
  device exploiting a bug in the parsing of its descriptor or reports can't
  create a keyboard.

## Tests

`cargo test -p usbsas-hid` runs without a device or `/dev/uinput`. Real report
descriptors (boot mouse and keyboard, touch screen, keyboard + mouse receiver)
and hand-crafted edge cases are parsed and decoded down to the uinput events.
Mutated and random descriptors and reports check that the device can't make
`hid-user` panic.

## Packaging

`cargo deb -p usbsas-hid` builds the `usbsas-hid` package, see [kiosk
deployment](../doc/kiosk.md#debhid). It installs:

- a systemd unit running `hid-dealer` as the `usbsas-hid` user,
- a udev rule giving this user access to HID devices and to `/dev/uinput`,
- a modprobe configuration disabling the kernel HID drivers, and a
  `modules-load.d` file loading `uinput`.
