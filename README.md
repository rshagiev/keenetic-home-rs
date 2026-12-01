# Keenetic Home Drivers and HomeKit Bridge in Rust

Control selected household devices over the LAN from a small Linux host or Keenetic router. Run each driver from the command line, or use the HAP migration bridge to keep compatible Homebridge accessories in Apple Home.

| Component | What it does |
| --- | --- |
| [Royal Clima / AC Freedom](ac-freedom-rust/) | Local Broadlink UDP state and control for the tested Royal Clima Sparta |
| [Xiaomi Air Purifier 4](purifier-rust/) | Local miIO power, modes, speed, PM2.5, temperature, humidity and filter reporting for `xiaomi.airp.mp4` |
| [Apple TV Companion](apple-tv-rust/) | Discovers Apple TV on the LAN, verifies its Companion pairing and sends sleep |
| [Exit scene timer](scene-rust/) | Runs Apple TV sleep and a delayed authorized intercom command on the original chroot layout |
| [HomeKit bridge](main-hap-rust/) | Reuses the original HAP graph, accessory IDs and controller pairings |

## Start with a read-only device check

Use current stable Rust. Replace the examples with the device's LAN IP and MAC address. The air conditioner must already be on the same network.

```sh
cargo build --locked --release --manifest-path ac-freedom-rust/Cargo.toml
./ac-freedom-rust/target/release/kn1012-aircon status \
  192.168.50.12 02:00:00:00:00:12
```

For the purifier, create a private JSON file containing your device's IP and 32 hexadecimal characters from your own miIO token. Protect the file with mode `0600`.

```json
{
  "purifier": {
    "ip": "192.168.50.13",
    "token": "REPLACE_WITH_YOUR_MIIO_TOKEN"
  }
}
```

```sh
cargo build --locked --release --manifest-path purifier-rust/Cargo.toml
./purifier-rust/target/release/kn1012-purifier status /private/path/purifier.json
```

For Apple TV, create a mode-`0600` JSON file with `credentials` (the Companion credential string from your existing pairing, for example from [pyatv](https://github.com/postlund/pyatv)). An optional private IPv4 `address` gives a previously known address priority. The driver discovers current endpoints with Bonjour and verifies them against the pairing. Use `check` to verify it before using `sleep`.

```sh
cargo build --locked --release --manifest-path apple-tv-rust/Cargo.toml
./apple-tv-rust/target/release/kn1012-apple-tv check /private/path/apple-tv.json
```

## HomeKit migration and exit timer

The bridge expects a compatible Homebridge export with the air conditioner, purifier and exit accessory. The standalone drivers above work on their own. Fresh commissioning of this HAP bridge and a one-step clean-disk Keenetic installer are outside this release.

```sh
sh main-hap-rust/build.sh test
sh main-hap-rust/build.sh native /tmp/kn1012-home
node main-hap-rust/export.cjs capture /path/to/homebridge/state \
  /path/to/homebridge /private/path/layout.json
/tmp/kn1012-home check /private/path/layout.json /path/to/homebridge/state/persist
```

The exporter expects Homebridge 2.5.0 and the matching HAP-NodeJS installation. It validates the graph against the published configuration. Back up the pairing data, stop the old server and use `kn1012-home serve LAYOUT PERSIST LAN_IP` on the same private LAN address and TCP port 52163. The bridge expects the device executables at `/opt/homebridge/local-devices/` and the exit executable at `/opt/homebridge/exit-scene/` inside the deployment root. Change these locations in [the driver wiring](main-hap-rust/src/devices.rs) if your layout differs.

The timer waits 23 seconds before sending an open command. It uses `/var/lib/homebridge/exit-scene.json` and a configured [Ufanet relay](https://github.com/rshagiev/ufanet-homekit-rs). Run `kn1012-exit-scene check` for a door permission dry run. Test a real door command separately with the owner at the door. The timer verifies command acknowledgement. Physical door position is out of band.

## Build and test

Run ordinary crates using `cargo test --locked --manifest-path COMPONENT/Cargo.toml`. Use the HAP build script for the bridge because it verifies and patches a pinned dependency. For ARM64 musl, install the target with `rustup target add aarch64-unknown-linux-musl`, then use Cargo's `--target aarch64-unknown-linux-musl` or the HAP build script's `arm64 OUTPUT` mode. Provide a compatible C toolchain when a dependency requires it.

## License

The project's code is [MIT](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) for the protocol references and HAP dependency.
