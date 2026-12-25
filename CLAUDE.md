# CLAUDE.md

Notes for Claude working on Carlita. See `README.md` for what the project is.

## Git workflow

- **Commit and push directly to `main`.** Don't create feature branches or open pull requests
  unless the owner asks for one.
- Claude Code setups (the web version especially) may create their own working branch for the
  session. Even then, don't use that branch: commit on `main` and push `main`
  (`git push origin HEAD:main`). Don't push the session branch.
- This is a solo project: branches and PRs add very little here and create unwanted overhead.

## Versions, builds and updates

(owner, 2026-12-23) The version is in `Cargo.toml`, the build is the `ci.yml` run number (never
rename the file: that restarts the count), the channel release, dev or local (`APP_BUILD` /
`APP_CHANNEL` at compile time). CI publishes a passing main to the rolling `dev` pre-release and a
`v<version>` tag as a release (`.github/scripts/publish-release.sh`). `crates/carlita/src/update.rs`
has the About line and the daily update check (off by default in local builds; choices in
`update.json`): it only notifies and links, never downloads or installs. Keep Actions artifact names
(Yoink follows them). Never create a version tag or release without asking.

(owner, 2026-12-25) Everything about the update check (on/off, Releases/Dev builds, Check Now
with its answer, Get it) is in the About dialog, not in the settings, in every one of the owner's
desktop apps. Check Now checks at once, whatever the daily limit and the on/off say.

## Lunar Magma, About and the licence

- Lunar Magma is the name the owner publishes this software under (owner, 2026-12-21). The About dialog (`about.slint`, opened at the bottom of the System page) shows its logo.
- The logo is three white layers in `assets/lunar-magma/` (moon, lunar, magma) that `LunarMagmaLogo` colours with the theme's paint; the README uses `lunar-magma-{dark,light}.svg` beside them.
- Our own code is MIT (`LICENSE`), but the built app as a whole is under the GPL 3 (`licenses/GPL-3.0.txt`, which every package ships) because of Carla, which it's built on (`carla-sys` stays GPL-2.0-or-later). Keep saying so in the README and the About dialog, and don't promise MIT for the binaries.
