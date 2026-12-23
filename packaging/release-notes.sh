#!/bin/bash
# Prints the description of a release for the repository's releases page:
# its section of CHANGELOG.md, and what the attached files are.
#
#     packaging/release-notes.sh VERSION REPOSITORY
#
#   REPOSITORY  owner/name on GitHub, for the verification command
set -euo pipefail
[[ $# -eq 2 ]] || { sed -n '2,7s/^# \{0,1\}//p' "$0" >&2; exit 2; }
version=$1
repository=$2
changelog=$(dirname "$(dirname "$(realpath "$0")")")/CHANGELOG.md
notes=$(awk -v heading="## $version" '$0 == heading { found = 1; next } /^## / { found = 0 } found' "$changelog")
[[ -n ${notes//[[:space:]]/} ]] || { echo "CHANGELOG.md has no section $version" >&2; exit 1; }
arch=x86_64
cat <<NOTES
${notes#"${notes%%[![:space:]]*}"}

### Files

- \`athelion-$version-1-$arch.pkg.tar.zst\`: the Arch Linux package (\`pacman -U\`).
- \`athelion-$version-$arch-linux-gnu.tar.gz\`: the programs for other x86-64
  distributions with glibc, with the systemd unit, the settings file and
  the installation notes (\`INSTALL.md\`).
- \`SHA256SUMS\`: checksums of both (\`sha256sum -c SHA256SUMS\`).

The files were built from this tag by the repository's release workflow and
are signed with a GitHub artifact attestation (Sigstore), which records the
commit and the workflow that produced them. To verify a download:

\`\`\`sh
gh attestation verify athelion-$version-1-$arch.pkg.tar.zst --repo $repository
\`\`\`
NOTES
