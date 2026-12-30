# Preparing a Tokenmetry release

Run **Prepare Tokenmetry release** from the Actions tab. The default run
builds the client and self-hosted server for Apple Silicon and Debian 12
(arm64 and amd64), runs their Rust suites, and produces an unsigned
release-candidate workflow artifact. It includes both source archives, six
binary packages and a manifest named SHA256SUMS. Download the combined
artifact from the completed run. If a rerun is authorized, rerun the complete
workflow so every candidate part belongs to the same run attempt.

For a release, dispatch the workflow on the approved protected tag
tokenmetry-vX.Y.Z matching the client version. Select **attest** and enter
the full approved public commit SHA. The workflow verifies the tag, the
checkout and its ancestry on master, then creates provenance for the
candidate files in the GitHub attestation store.

Before dispatching, configure the public-release-attestation environment
with a required independent reviewer, self-review prevention and a
deployment restriction for the approved release tag. The repository
administrator sets its APPROVED_RELEASE_COMMIT variable from the recorded
approval. The attestation job requires that value to match the dispatch.

Review the candidate and the run, then verify every asset against the
repository, workflow, tag and approved commit. For example, set tag to the
approved tag and commit to the approved SHA, then run this in the candidate
directory:

    (
      set -eu
      sha256sum --strict -c SHA256SUMS
      for file in *.deb *.tar.gz SHA256SUMS; do
        gh attestation verify "$file" \
          --repo herakles-analytics/tokenmetry \
          --signer-workflow herakles-analytics/tokenmetry/.github/workflows/release.yml \
          --source-ref "refs/tags/$tag" --source-digest "$commit"
      done
    )

Sign the verified manifest on the protected release signing machine using
the Herakles Analytics AB release key. Confirm its primary fingerprint
5CF312B80386EF97B50E9E02B2DDE30008A974DB against the independently published
[company record](https://tokenmetry.eu/release-key.txt). Verify this record
independently before the first release.
Verify the detached signature and the manifest in the review directory:

    gpg --assert-signer 5CF312B80386EF97B50E9E02B2DDE30008A974DB \
      --verify SHA256SUMS.asc SHA256SUMS &&
      sha256sum --strict -c SHA256SUMS

Release maintainers run the private upload gate on the exact directory
before granting upload access. It checks the independently approved manifest
digest, complete inventory, file types and hashes, and scans archive contents
for private paths and secrets. Attach only the eight verified assets, the
unchanged manifest, its detached signature and the release public key.
Review the draft, publish the
immutable release through its separate approval, then download and verify
the published assets.

## Signing key changes

For planned rotation, publish the replacement public key and fingerprint
on the company-controlled channel before signing with it. Record the first tag
using the new key and retain older public keys for historical verification.
If a signing subkey is compromised, stop releases and revoke it with the
offline primary key. If the primary key is compromised, publish its stored
revocation certificate and establish a new primary key through the company
channel. Document which releases require fresh verification before resuming.
