# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `scripts/doctor.sh`: a read-only health check that tells you why your headset isn't working (not installed, helper missing its capability, services down, missing ChatMix sinks, leftovers from v1/v2, unsupported device) and prints the fix for each problem.
- `AGENTS.md`: a guide for coding agents (Claude Code, Codex, ...) helping someone set up their headset or contributing to the project.

### Fixed

- Arctis Nova 3 (wired) now connects: commands were sent to its media-keys interface instead of the vendor one, so the headset never answered and showed as "No device detected" (#92).
- Arctis Nova 5 / 5X now connects: its status replies carry no report ID, so they were discarded and the headset was never seen as connected, leaving the daemon waiting for a wireless event forever with only the microphone controls usable (#94).
- The Arctis Nova Elite base station 1038:2272 is now listed. Also, a device with a product ID not yet listed in its config (for example the Arctis Nova Elite base station with 1038:2272) is now recognised by its USB product name, as in 2.x, instead of being skipped; the daemon logs a warning asking to add the PID to the variants (#88).
- Arctis Pro Wireless now connects: the HID access helper accepts its HID-only control device (1038:1290, whose audio is on the sibling device 1038:1294), the daemon reads its settings and battery and saves settings to the base station on shutdown, and audio goes to the stereo game output instead of the mono chat one.
- Arctis Pro GameDAC now connects: the HID access helper accepts its HID-only control device (1038:1280, whose audio is on the sibling device 1038:1282) instead of rejecting it with "no USB audio interface on parent device" (#90).
- The virtual sinks (Arctis_Media, Arctis_Chat) are now recreated, with their loopbacks, ChatMix and equalizer, and the noise cancellation, voice changer and `Arctis_Manager_Mic` source are rebuilt, when the audio server (PipeWire/PulseAudio) restarts while the daemon keeps running, instead of staying gone until the daemon is restarted by hand (#91).
- Diagnostics no longer lists the USB audio side of a split-control headset (for example the Arctis Pro Wireless 1038:1294) as "Not supported yet" when its control sibling is supported, and the daemon now logs at warning level when the HID helper refuses to open a device (#93).
- Re-applying saved settings on reconnect no longer resets the settings you never changed in the same group (for example the other equalizer bands) to their minimum: they keep the value the device just reported.

## [3.0.0-beta5]

### Added

- `make desktop-test` runs the launcher shortcut, the legacy tray icon, the Plasma widget, the GNOME extension and the main window on containerised Cinnamon, KDE Plasma and GNOME in light, dark and mixed themes, and opens a screenshot comparison report.

### Fixed

- Dark icons on dark themes across desktop environments, Cinnamon in particular:
  - the tray icon is recoloured by the panel, so it stays visible on a dark panel even when applications use a light theme;
  - the application launcher has its own coloured icon, readable on light and dark docks, panels and menus;
  - the sidebar icons of the main window no longer disappear.
- The main window follows GNOME's dark style.
- The GNOME Shell extension declares support for GNOME 51.
- The GUI no longer fails to start on Python 3.15 (for example on Fedora 45).

## [3.0.0-beta4]

### Added

- Diagnostics page in the GUI: lists the SteelSeries devices the system sees and whether each is supported, with a "Copy details" button and, for unsupported audio devices, a shortcut to the new-device issue form pre-filled with the hardware IDs.
- Debug bundle: "Create debug bundle..." on the Diagnostics page collects everything needed for a bug report into a `.tar.gz`. An optional "Listen time" records what the headset sends while you reproduce the problem, and a graphical prompt asks for the privileges it needs when there is no terminal.
- "Report bug" button (with a bug icon from the icon theme) on the Diagnostics page: offers to create a debug bundle first, then opens the GitHub issue page so you can attach it.
- Update check: the GUI tells you when a newer GitHub release exists; clicking the version in the footer checks on demand.
- `make container-build-{rpm,debian-deb,ubuntu-deb}` build the distro packages in containers on real Fedora, Debian and Ubuntu images, optionally for this machine's own release (`CURRENT_VERSION=1`).

### Fixed

- A package built for one Fedora release and installed on the next no longer fails with `No module named 'linux_arctis_manager'`.
- The Arch package builds the current release instead of `3.0.0alpha1` and pins the source checksum (#87).
- The signed `SHA256SUMS` of a release now also covers the distro packages and `install.sh` (#87).
- Virtual sinks are no longer created and immediately removed when the dongle is plugged in with the headset turned off.

## [3.0.0-beta3]

### Added

- New "Remove Virtual Sinks After (seconds)" setting keeps the virtual sinks across brief headset disconnects.

### Changed

- The prebuilt tarball now ships `generic` (OpenSSL 3) and `generic-ossl4` (OpenSSL 4) variants, and `scripts/install.sh` picks the right one.
- New application and system tray icons.
- The ChatMix dial no longer changes the default output volume or triggers the desktop volume OSD (#81).

### Fixed

- Nova Pro Omni and Nova Elite: the ChatMix dial now works (#84).
- Device tab: all controls show up straight away on Nova Pro Omni, Nova Elite and other devices, and write-only settings are no longer hidden.
- Device tab: settings changed on the headset itself update immediately.
- Arctis Pro Wireless: writes could hit the wrong setting.
- Status tab: added missing labels, and stream mix volumes show as percentages.
- GUI no longer leaks D-Bus connections that could disconnect unrelated apps (#82).
- Virtual sinks are no longer recreated every second after a USB glitch.
- Unplugging a headset or dongle is now always detected.
- Unplugging an unmanaged HID device (e.g. the charging cable) no longer removes the virtual sinks (#81).
- Streams playing on `Arctis_Chat` return to it after a reconnect (#81).

## [3.0.0-beta2]

### Added

- The Arctis GameBuds X charging case's battery levels, charging state and lid status now show up next to the earbuds, and the tray and the Plasma widget display the earbud batteries as reported by the case alongside the case's own battery.

### Fixed

- Linux Mint, Ubuntu 24.04 and other distributions shipping WirePlumber 0.4.x: installing Arctis Manager no longer makes WirePlumber crash-loop and take every audio device with it. Thanks to Zalko for the report and the diagnosis, and to @Kathryl for helping to track it down.
- Arctis GameBuds X: the dongle and the charging case now work on real hardware, and the same changes are applied to the original GameBuds (untested). Thanks to @squeedledorf.
- With several devices connected (such as the GameBuds dongle and its case), status and settings always act on the headset instead of whichever device was listed first.
- The background services no longer start for system users (for example the login screen's session). Thanks to @Kathryl (#77).
- The "Hide Physical Sink" WirePlumber policy is now registered correctly, so it loads on Debian and its derivatives. Thanks to @Kathryl (#78).

## [3.0.0-beta1]

### Added

- User-level installer (`install.sh`) for SteamOS and any other distro: installs prebuilt binaries under `~/.local` with one command, checks prerequisites before changing anything, asks for confirmation at every security-relevant step, and supports upgrade (only the changed dependencies are downloaded), `--pre-release`, `--version`, `--dry-run`, `--diagnose` and `uninstall`.
- Release tarballs are now signed (SSH signature over `SHA256SUMS`); the key fingerprint and manual verification steps are in the README.
- Optional "Hide Physical Sink" General setting: hides the physical Arctis sink from the desktop's quick-settings output picker while the virtual `Arctis_Media`/`Arctis_Chat` sinks are active (needs WirePlumber; greyed out with an explanation otherwise).
- At-a-glance battery and chat/game mix bars in the tray tooltip, the Plasma widget and the GNOME extension, hidden on devices that don't report them.
- GitHub issue forms for installer problems, headset troubleshooting, new devices and general bugs.

### Changed

- Unavailable settings are greyed out in the GUI, with a tooltip explaining why.
- Application stream monitoring uses a persistent PipeWire/PulseAudio connection instead of repeatedly spawning `pactl`.
- Audio loopbacks no longer force a fixed latency, letting PipeWire align them with the driver.
- Uninstalling now also removes the WirePlumber policy script and restarts WirePlumber.
- CI: weekly CVE audit of the Python dependencies; Fedora COPR install/uninstall documented in the README.

### Fixed

- Arctis 7+ family headsets (7+, 7P+, 7X+, 7+ Destiny 2) no longer get stuck on "headset not ready" (GH #71).
- A multi-interface headset (e.g. Arctis Nova 7 Gen 2) no longer starts one worker per hidraw interface when udev omits the interface number (GH #72).
- Active streams are moved off the virtual sinks before they are torn down when a wireless headset disconnects (GH #73).
- `pipewire-pulse` no longer spins at 100% CPU because of the loopback latency setting, and the stream monitor no longer feeds on its own events when no per-app overrides exist.
- The systemd unit templates pointed to a wrong `Documentation` URL.

## [3.0.0-alpha7]

### Added

- AI Voice Changer (RVC): real-time voice conversion with a guided calibration wizard, model management (HuggingFace search/download or local files), and auto-tune.
- Noise Cancellation panel with presets and full manual control.
- Hardware EQ support for the Nova Pro family, with a per-channel backend selector (Auto / Software / Hardware).
- Per-application EQ and Noise Cancellation overrides, including switching by focused window on Hyprland, Sway, and X11.
- EQ presets (10-band and 15-band) with a curve editor.
- Audio output can be redirected automatically on headset connect/disconnect.
- Device settings now persist across daemon restarts.
- GUI shows the daemon version and upgrades/starts the background service automatically.
- Rust daemon (v3): rewrite of the background service, with support for the entire device lineup (Nova 5, Arctis 7+, Nova Pro Wired/Wireless/Omni, Nova Elite, Nova 7, Nova 7 Gen2, Nova 3/3X/4/4X, Arctis 7, Arctis 1 Wireless, Arctis 5, Arctis 9, Arctis Pro/Pro Wireless/Pro GameDAC, Arctis GameBuds) — see `docs/device_compatibility.md` for the full capability matrix.
- KDE Plasma 6 widget (plasmoid): status and a configurable set of quick-access controls in the Plasma panel, positioned by Plasma itself, plus a button to open the main app window. Ships as its own `linux-arctis-manager-plasma-widget` package (Fedora subpackage, Debian binary package, Arch split package) across the same build matrix as the main package.
- GNOME Shell extension (45+): same status + configurable quick settings + open-main-app button, in the top panel. Ships as its own `linux-arctis-manager-gnome-extension` package, same build matrix as the Plasma widget.

### Changed

- Voice Changer's Enable control is now a tri-state switch (off / on for this session / on, starts with the daemon).
- The background daemon has been rewritten from Python to Rust; the GUI is unchanged.
- EQ changes apply live to the running audio graph instead of reloading it.
- Noise Cancellation now runs as a single audio device instead of one per effect stage.
- Device detection now matches primarily by product name, falling back to product ID.
- Side navigation now uses icon buttons instead of text labels.
- The Voice Changer panel is labelled "(Preview)".
- README's Supported Devices table rewritten and re-checked against SteelSeries' own device specs.
- CI now enforces Python code quality (`ruff`, `basedpyright`, coverage floor) alongside the existing Rust checks (`cargo-deny` added).
- SAST, Python CI, Rust CI, and the install-test matrix no longer re-run on tag pushes (only on branch pushes and PRs) — a tag points at a commit its branch push already ran them against.
- `release.yaml` now publishes tagged builds to COPR (`elegos/linux-arctis-manager` for stable tags, always also to `elegos/linux-arctis-manager-testing`), gated behind maintainer approval on a `release-stable`/`release-testing` GitHub Environment, with the `%changelog` entry generated from the GitHub Release's draft notes. Also runnable manually, either through `release.yaml`'s own `workflow_dispatch` or directly as its own "Publish to COPR" entry in the Actions tab, to (re)publish an existing tag without recreating its release.

### Removed

- The old Python daemon and everything only reachable from it, now that the Rust daemon covers its functionality. `lam-cli` is trimmed to its device-introspection subcommand.

### Fixed

- Byte-order mismatch that corrupted custom EQ gain on Nova Pro Wireless, Nova Pro Wired, Arctis 7+, and Nova 7.
- GUI's automatic service restart now targets the actual installed v3 systemd units.
- Noise Cancellation no longer swallows quiet consonants.
- `SetNCSettings` no longer force-persists the preset as "off": Noise Cancellation has no autostart/session-only tri-state like Voice Changer — any preset other than "off" is always active and now correctly reported back over D-Bus (was previously always reported as "off", regardless of the selected preset, and lost on daemon restart).
- EQ preset/gain changes no longer interrupt other apps' playback or leak PipeWire modules.
- Settings with many options no longer overflow the window; sliders no longer stutter while dragging.
- `lam-hidraw-helper` and the daemon's HTTP user agent now report the real project version instead of the crate-internal `0.1.0`/`CARGO_PKG_VERSION` placeholder.
- `pyproject.toml`'s version is now synced from the shared `VERSION` file before packaging (`make sync-version`), so a stale `pyproject.toml` can no longer ship a mismatched GUI version.
- Packaged systemd user services (`lam-daemon.service`, `lam-hidraw-helper.service`) could ship with a stale hardcoded `/usr/local` `ExecStart` path instead of the package's actual install prefix (`/usr`), if a leftover generated unit file from a prior local `make install` was picked up by the packaging build; the generation rule now always reruns instead of trusting file timestamps.
- `linux-arctis-manager-lang` now depends on `linux-arctis-manager` (rpm/deb/Arch), so uninstalling the main package always removes it too instead of leaving it behind as an orphan.
- The bundled Python venv's `python3` could be a dangling symlink on install (`lam-gui: ... File o directory non esistente`), on any system whose `/usr/sbin` isn't a symlink to `/usr/bin` (e.g. installs predating Fedora's `/usr`-merge): the RPM build container resolves plain `python3` to `/usr/sbin/python3` first (PATH order), and `python3 -m venv` bakes that unresolved path in verbatim. `make install-python` now resolves `python3` to its canonical, real path before creating the venv.
- The tray icon's SVG is now parsed with `defusedxml` instead of the stdlib `xml` module (XXE hardening flagged by code scanning; the icon is a bundled local asset, but the fix removes the risk class outright instead of relying on a suppression comment).
- GNOME Shell extension's `metadata.json` now declares support up to GNOME 50 (was capped at 49), so it no longer shows as incompatible on Fedora 44.
- Focus monitor no longer spams `starting xprop` / `xprop exited` every 2 seconds on GNOME Wayland: `DISPLAY` is set there for XWayland compatibility even though Mutter never mirrors `_NET_ACTIVE_WINDOW`/`_NET_CLIENT_LIST` onto that root window, so the X11 backend was being selected and immediately failing in a loop; it's now correctly reported as unsupported like other GNOME Wayland sessions. The X11 backend also now gives up and logs once instead of retrying forever if `xprop -spy -root` keeps exiting immediately for any other reason.
- Devices whose stream-volume/chat-mix values only ever arrive as unsolicited notifications (e.g. Nova Elite) could show only their polled settings (e.g. just OLED Brightness) after a cold daemon start, only gaining the rest once the headset was later power-cycled: a notification buffered ahead of a sync-read reply during startup was silently discarded instead of being dispatched, so its value never reached the settings panel until a later reconnect happened to deliver it while the event loop was already running.
- Arctis Nova 7 family (Gen 1, Gen 2, and Gen 2-firmware-on-Gen-1-hardware; e.g. PID `0x22A1`, Nova 7P) could get stuck logging "headset not ready, waiting for wireless event" forever, even with the headset genuinely on, paired, and playing audio: the device's unsolicited/wireless-connection-changed notifications arrive on a distinct HID interface (5) from its command channel (3) — confirmed against the decoded vendor spec (identical across all 15 Nova 7 family TX variants, no per-SKU exception) and a real bug report's hidraw capture — but the daemon only ever listened on the command interface. The engine now opens a device's declared `sync_interface` as a second hidraw connection whenever it differs from `command_interface`, forwarding its reports into the same status/D-Bus pipeline; this is generic support, not Nova 7-specific — the same fix also silently activates already-correct `sync_interface` config that was previously parsed but never used on Nova 4, Nova 5, Nova 3 Wireless, both Arctis GameBuds variants, Arctis 9, and Arctis Pro Wireless. The separate Arctis 7+ family shows the same raw-spec-vs-v2 discrepancy but wasn't changed — no equivalent real-hardware confirmation yet.
- Arctis Nova 7 family, second half of the same hang: even once the interface above woke it up, `device_init` still never succeeded, because the command interface's own replies were being silently discarded too. Root cause: this HID interface has no Report ID in its descriptor, and Linux's hidraw needs a synthetic leading report-id byte on writes regardless (`hidraw_write` always treats the first byte as a report id to strip) but never adds one back on reads — so every real reply arrived one byte short of what the engine expected, every time, forever. Confirmed with a real `hid-recorder` capture on a bug reporter's own hardware (a second, independent reader on the same hidraw node running alongside the stuck daemon) and decoded field-by-field against the byte shift — every value sane (paired/connected, 100% battery, discharging). Devices can now declare `hid.unnumbered_reports: true` to have the engine synthesize the missing byte back onto every read, transparently, so no struct or byte-offset elsewhere in that device's config needs to account for the asymmetry. Applied to the whole Nova 7 family; the Gen 1/7P instances are inferred by same-hardware-family analogy rather than independently captured, but fail loud (not silently) if that inference is ever wrong, so it's safe to ship ahead of separate confirmation.
- Arctis Nova 7 family: once connected, the hardware chatmix dial had no effect on audio at all, even though the same bug reporter's `hid-recorder` capture proved the device was sending correct, live `0x45` chatmix events on the wire. The engine's live audio-rebalancing and virtual-sink wireless-connect/disconnect lifecycle only ever look at fields literally named `chatmix_game`/`chatmix_chat`/`radio_connection_status` in the device's reported status (the convention already used by the Nova Pro Wireless/Omni and Nova Elite configs), but this family's `headset_status` struct instead called them `game_chatmix_level`/`chat_chatmix_level`/`connection_status` — so every value reached the status map under a key nothing was ever looking for. Renamed to match the shared convention across all three Nova 7 device files; an audit found the identical mismatch, same field names, also present (independently of this bug report, no per-family confirmation needed — it's a pure string-match bug, not a protocol one) on Nova 4, Nova 5, and Arctis Nova 3 Wireless, fixed the same way in the same pass.

## [2.4.1]

## Added
- Support for Arctis Nova Pro Wireless (225d)
- Added install script by @HelpfulSoft1207

## [2.4.0]

## Added
- Support for Nova Pro Wired - @HelpfulSoft1207
- Support for Nova 7 Plus - @debbiedi
- Support for Nova 5X (variant 2264)

## Fixed

- After USB error teardown, the daemon now actively re-detects the device instead of relying solely on systemd to restart it (fixes [#23](https://github.com/elegos/Linux-Arctis-Manager/issues/23))
- `CoreEngine.device_settings` is no longer uninitialized when no recognized device is connected; `lam-gui` no longer crashes with `AttributeError` in that scenario (fixes [#27](https://github.com/elegos/Linux-Arctis-Manager/issues/27))
- Systray app's name set to "Arctis Manager", instead of the anonymous "lam-gui"

## [2.3.1]

## Added

- Single-instance enforcement for `lam-daemon` via PID file in `XDG_RUNTIME_DIR`
- `--replace` flag for `lam-daemon` to stop running instance and start a new one

## Fixed

- USB I/O errors (errno 5/32) after system suspend/resume no longer cause infinite log spam and 100% CPU usage; the daemon now tears down the stale USB handle and waits for the device to re-enumerate, exiting cleanly for systemd to restart if recovery fails (fixes [#23](https://github.com/elegos/Linux-Arctis-Manager/issues/23))

## [2.3.0]

## Added

- `discrete_map` setting type
- `lam-cli setup` all-in-one setup script

## Changed

- Updated `uv` and relative build tools to version 0.10.11
- Updated `slider` configurations to `descrete_map` ones where a mapping was set

## [2.2.1]

# Fixed

- Proper udev file content generation

## [2.2.0]

## Added

- Support for devices communicating on control endpoint (0x00)
- Support for Arctis Nova 7 family (thanks villain @ Discord!)
- Support for Arctis Nova 5 family (thanks @nrwlia!)
- `StatusChanged` and `SettingsChanged` Dbus signals (subscription model instead of polling one)

## Changed

- GUI now subscribes to Dbus signals instead of continuously poll the Dbus interfaces

## Fixed

- Re-initialize device on system wake up (after sleep)
- Ensure applications directory exists before creating the desktop entry
- Proper USB device claim
- Fix an issue incorrectly initializing the TOGGLE UI widget

## [2.1.0] - 4 March 2026

### Fixed

- Initialize device on awake after sleep
