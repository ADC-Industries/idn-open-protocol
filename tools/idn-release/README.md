# idn-release

Makes and checks the signed release files the IDN Site Manager hands to machines
(idn-site-manager.md §SM.9). IDN makes no releases of its own: a release is the carrying
application's (the program that installed IDN on the machines), named by its product
(`--product example-player`: a-z, 0-9 and -). The signing key is on a YubiKey (5.2.3 or
later: made there, never leaving it; each signature needs its PIN and a touch) or in a
key file sealed with a passphrase.

## The key a carrier registers

`idn-release pubkey --card` (or `pubkey --key FILE`) prints the key's public half, 64 hex
characters. The carrier's installer registers it on each machine with its product and
its install command:

    idn-node update carrier example-player --key HEX --run "/opt/example/install {package}" --installed-version 1.4.0

and the Site Manager trusts it too, for that product's releases only:
`IDN_RELEASE_KEYS=example-player:HEX[,PRODUCT:HEX…]`, or `PUT /api/releases/keys
{"keys": [{"product": "example-player", "key": "HEX"}]}` on a Site Manager reached over
the link.

## A key file

`idn-release keygen E:\release.key`: a key in a file on a USB stick, sealed with a
passphrase (12+ characters); it prints the public key (`pubkey --key FILE` prints it
again, no passphrase needed). To sign: `make --key FILE`, which asks the passphrase. Keep
the stick unplugged and locked away, the passphrase written down elsewhere.

## Once, for each YubiKey (a main one and a spare)

With the YubiKey plugged in:

- `idn-release card-status`: the YubiKey is seen (its firmware must be 5.2.3 or later).
- `idn-release card-pins`: change the PIN (factory 123456, 6+ characters) and the admin
  PIN (factory 12345678, 8+). Three wrong PINs lock it (the admin PIN unlocks); three
  wrong admin PINs and the OpenPGP part must be reset (its key is then gone).
- `idn-release card-keygen`: a new signing key on the YubiKey (one there is replaced). It
  names the YubiKey before it asks, and prints the public key for the carriers'
  registrations. Register the spare's too, and keep it locked away.

With more than one plugged in, say which: `--card IDENT`, as `card-status` names it. An
option a command doesn't know is refused.

## Each release

    idn-release make --card --product example-player --version 1.5.0 --notes "What is new" \
        --package windows-x86_64=ExampleSetup.exe --package linux-x86_64=example_1.5.0_amd64.deb \
        example-1.5.0.idnrelease

(`--product example-player@beta`: on the beta track.) Each package is what the carrier's
install command takes as `{package}` on that system. Upload the file to the Site Manager
and offer it: it goes only to the machines that application carries.

`idn-release show FILE` checks a release against the carrier's key (`--key HEX`, required).

Linux builds need the PC/SC library (`libpcsclite`; to build, `PCSC_LIB_DIR` may point at
a folder with `libpcsclite.so`); running there needs `pcscd`.
