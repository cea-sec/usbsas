# Certificates for the remote servers

The station talks HTTPS to the analyzer, network destinations and network source
(see [remote servers](./configuration.md#remote)). usbsas only accepts
`https://` URLs and TLS 1.3, and checks the servers' certificates against the
system trust store. This page describes how to set that up. Running a PKI is out
of the scope of usbsas: if you already have one, only the [station](#station)
part is needed.

* [What the station expects](#requirements)
* [A small CA with step-ca](#stepca)
* [Station configuration](#station)
* [Checks](#checks)

## <a name="requirements">What the station expects</a>

- Servers support **TLS 1.3**. TLS 1.2 servers are refused.
- Their certificate is valid for the **host name of the URL** (in the subject
  alternative names), and they send the intermediate certificates along with
  it.
- The certificate chains up to a CA the station trusts. The station should
  trust **only your CA**.
- **Revocation is not checked** (no CRL, no OCSP): use **short-lived
  certificates** (a few days at most) renewed automatically, so a compromised
  key stops being accepted quickly.
- The station's **clock** must be right: certificate validity is checked
  against it.
- The station doesn't authenticate itself with a TLS client certificate. Servers
  authenticate it, and its users, with Kerberos if `krb_service_name` is set.

## <a name="stepca">A small CA with step-ca</a>

[step-ca](https://smallstep.com/docs/step-ca/) is a small open source CA that
fits these needs: it issues short-lived certificates by default (24 hours) and
its client, `step`, renews them automatically. Any other CA works as well.

Install `step-ca` and `step` (package `step-cli`) on the CA machine, and `step`
on each server, following the [installation
documentation](https://smallstep.com/docs/step-ca/installation/).

### Create the CA

On the CA machine, as the user that will run it:

```shell
$ step ca init --deployment-type standalone --name "usbsas CA" \
      --dns ca.your.domain --address :443 --provisioner admin
```

This creates a root and an intermediate CA, and asks for their password. The
root certificate is `$(step path)/certs/root_ca.crt`: it is the one to install
on the station. Note its fingerprint, needed to bootstrap the servers:

```shell
$ step certificate fingerprint $(step path)/certs/root_ca.crt
```

step-ca only needs the intermediate key to sign certificates: once the CA is
set up, move the root key (`$(step path)/secrets/root_ca_key`) offline.

Start the CA, as a systemd service in production (see [running step-ca as a
daemon](https://smallstep.com/docs/step-ca/certificate-authority-server-production/#running-step-ca-as-a-daemon)):

```shell
$ step-ca $(step path)/config/ca.json --password-file /path/to/password
```

Certificates are valid 24 hours by default; the bounds can be changed with
`defaultTLSCertDuration` and `maxTLSCertDuration` in `ca.json` (`claims`).

### Server certificates

On each server (analyzer, upload, download), trust the CA, then request a
certificate for the host name used in the station's configuration:

```shell
$ step ca bootstrap --ca-url https://ca.your.domain --fingerprint <root fingerprint>
$ step ca certificate analyzer.your.domain server.crt server.key
```

`server.crt` contains the certificate and the intermediate CA: configure the
web server (or the TLS reverse proxy in front of the application) with
`server.crt` and `server.key`, and with TLS 1.3 enabled.

Renew the certificate before it expires, and reload the web server each time:

```shell
$ step ca renew --daemon --exec "systemctl reload nginx" server.crt server.key
```

or with the `cert-renewer@` systemd units described in [renewal using
systemd timers](https://smallstep.com/docs/step-ca/renewal/#renewal-using-systemd-timers).
Servers that already handle ACME (Caddy, certbot, Traefik...) can instead
use step-ca's [ACME provisioner](https://smallstep.com/docs/tutorials/acme-protocol-acme-clients/).

The demo `usbsas-analyzer-server` serves HTTPS with `--cert server.crt --key
server.key`, and reloads them when they change: no reload command is needed
after a renewal.

## <a name="station">Station configuration</a>

### Trust your CA

Copy the root certificate (PEM, with a `.crt` extension) and update the trust
store:

```shell
$ sudo cp root_ca.crt /usr/local/share/ca-certificates/usbsas-root.crt
$ sudo update-ca-certificates
```

### Distrust the public CAs

Disable every CA shipped by the `ca-certificates` package (a `!` before a line
of `/etc/ca-certificates.conf` disables it), then rebuild the trust store from
scratch. Certificates of `/usr/local/share/ca-certificates` are not listed in
this file and stay trusted.

```shell
$ sudo sed -i 's|^mozilla/|!mozilla/|' /etc/ca-certificates.conf
$ sudo update-ca-certificates --fresh
```

So that package updates don't add new public CAs back:

```shell
$ echo "ca-certificates ca-certificates/trust_new_crts select no" | sudo debconf-set-selections
```

Every other TLS client of the station now also only trusts your CA. For
**package updates**, this doesn't weaken anything (apt checks the signatures of
the repositories, not their certificates), but an `https://` mirror is then
refused. Use an internal mirror or apt proxy with a certificate from your CA, or
`http://` mirrors (still checked by their signatures). The same goes for the
other servers the station talks TLS to (NTS, log server...): use internal ones.

### OpenSSL configuration

usbsas uses the system OpenSSL. Keep `/etc/ssl/openssl.cnf` as shipped by
Debian (it requires security level 2), or harden it; never lower it.

### Clock

Synchronize the clock with an NTP server of your network
(`systemd-timesyncd`, or `chrony`, which supports authenticated NTS) and allow
it in the firewall. A clock set in the future, or in the past, makes valid
certificates rejected, or expired ones accepted.

### URLs

Use the host names the certificates were issued for in the URLs of
`/etc/usbsas/config.toml` (`[analyzer]`, `[[networks]]`, `[source_network]`),
for instance `https://analyzer.your.domain/api/scanbundle`. The station doesn't
need to reach the CA itself.

## <a name="checks">Checks</a>

On the station (`openssl` package), check that each server is accepted with
TLS 1.3:

```shell
$ openssl s_client -connect analyzer.your.domain:443 -tls1_3 \
      -verify_hostname analyzer.your.domain -verify_return_error </dev/null
```

The output must show `Verify return code: 0 (ok)` and `TLSv1.3`.

Check that only your CA is trusted (the number printed must be the number of
CAs you installed):

```shell
$ grep -c "BEGIN CERTIFICATE" /etc/ssl/certs/ca-certificates.crt
```

If the station can reach a public HTTPS site, connecting to it with the command
above must fail with `unable to get local issuer certificate`.

Finally, run a transfer with the analysis enabled and check the logs of
`usbsas-server` for TLS errors (`journalctl -u usbsas-server`).
