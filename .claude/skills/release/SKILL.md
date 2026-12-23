---
name: release
description: Prepare and publish a release of Athelion - version number, changelog and release notes, the checks before tagging, the tag, and the package definition for the AUR. Use when asked to release, tag or publish a version, or to write release notes.
---

# Releasing

A release is the tag `v<version>` on `main`. The repository forbids moving
or deleting tags and rewriting `main`: **a pushed tag is permanent**, and a
mistake in it can only be followed by another version. Everything that can
fail is therefore done before the tag.

## 1. Version

The version is `version` under `[workspace.package]` in `Cargo.toml`, and
`version` in `web/package.json`. Below 1.0:

- **patch** (0.1.0 → 0.1.1): fixes that change no documented behaviour;
- **minor** (0.1.0 → 0.2.0): anything an operator can notice, such as
  behaviour, options and settings, the API, the web UI, the unit, or what
  the package installs.

Change it in one commit with the changelog:

```sh
sed -i '/^\[workspace.package\]/,/^\[/s/^version = ".*"/version = "X.Y.Z"/' Cargo.toml
sed -i '0,/"version": ".*"/s//"version": "X.Y.Z"/' web/package.json
cargo build --workspace                                     # updates Cargo.lock
grep -n -e 'athelion-[0-9]' README.md packaging/README.md   # the examples
```

## 2. Changelog and release notes

`CHANGELOG.md` holds the notes of every release, newest first. Changes are
collected under `## Unreleased` as they are made; a release renames that
section to `## X.Y.Z` and leaves an empty `## Unreleased` above it. The
section of a release is also the message of its tag, so write it once.

Complete it from the commits since the previous tag, which may hold changes
nobody noted:

```sh
git log --reverse --format='%h %s%n%b' v<previous>..HEAD
git diff --stat v<previous>..HEAD -- README.md packaging crates/athelion-daemon/src/config.rs
```

Write for an operator who runs the previous release, not for a developer:

- **Group** entries under `Changed`, `Added`, `Fixed`, `Removed`, in that
  order, leaving out empty groups. Put what needs action on upgrade first,
  under `Upgrade notes`: a renamed setting, a changed default, a rule the
  firewall now needs.
- **Say what is observable:** the behaviour, the setting and its key, the
  limitation that was added or removed. One or two sentences each.
- **Leave out** refactoring, test changes and documentation edits, unless
  they change how the package is built or what a packager needs.
- Documentation addresses only, as everywhere in the repository, and no
  names of people, hosts, networks or trackers. Nothing from
  `LIMITATIONS.md`, which is not published.

## 3. Checks before the tag

On the commit that will be tagged, with a clean working tree; stop at the
first failure:

```sh
podman run --rm --cap-add NET_ADMIN -v "$PWD":/work:O docker.io/library/archlinux:base-devel /work/tools/ci.sh
(cd packaging/arch && makepkg -d -f)                # the package, from the commit
git grep -n -I -i -e LIMITATIONS -- . ':!.gitignore' ':!CLAUDE.md' ':!.claude'   # must find nothing
```

- The first line is what CI runs: a fresh container catches what the
  development machine hides (a newer lint, a missing lock file entry).
- The release workflow itself can be rehearsed before the tag exists
  anywhere else, with a local tag and the checkout as the "public"
  repository (delete the tag again if anything fails):
  `podman run --rm -v "$PWD":/work:ro -v <scratch>:/out docker.io/library/archlinux:base-devel /work/packaging/ci.sh file:///work /out`
- A check that was not run is named in the report to the maintainer; do not
  tag over it silently.

## 4. Tag and publish

Push `main` first and wait for its CI run to pass.

```sh
git push origin main
gh run watch                               # the CI run of that commit
# The tag message: the release's section of CHANGELOG.md, without its heading.
git tag -a vX.Y.Z -F notes.txt
git show vX.Y.Z --stat | head -20          # last look: the right commit, the right notes
git push origin vX.Y.Z
```

`notes.txt` is a scratch file outside the repository. A tag that exists only
locally can still be deleted and made again (`git tag -d`); after the push
it cannot. Push `main` and the one tag by name, never `--all`, `--tags` or
`--mirror`.

## 5. After the tag

The pushed tag starts the workflow `.github/workflows/release.yml`, which
builds the downloadable files in a fresh container (`packaging/ci.sh`),
signs them with an artifact attestation and publishes the release with the
changelog's section as its description (`packaging/release-notes.sh`).
Check its result:

```sh
gh run watch
gh release view vX.Y.Z
gh attestation verify <downloaded file> --repo <owner>/<name>
```

If the workflow failed, fix it on `main` and start it there by hand ("Run
workflow"): it then releases the tag of the version in `main`'s
`Cargo.toml`, with `main`'s scripts. Its `version` input builds an earlier
release instead, with the package definition of that tag, and does not mark
it as the latest. The workflow's actions are pinned to commits; update the
pins deliberately, from the actions' own repositories.

Never publish a package built by plain `makepkg` on a development machine:
its `.BUILDINFO` lists every package installed there.

`packaging/aur.sh <repository URL>` writes the files of an AUR package to
`packaging/aur`. Publishing them is the maintainer's step: it needs their
AUR account.

If the release build fails although the checks passed, the cause is in what
differs: the source comes from the published tag, and the version has no
commit suffix. Fix it on `main` and release the next patch version.
