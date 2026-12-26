# Notes for Claude

- Work on the one branch `testing`. No feature branches, no other pull requests.
- Compile: `cargo check --workspace --all-targets`.
- Nothing is decrypted, and no decryption library is shipped or named. Encrypted and protected channels are refused.
- Tests never play sound, never touch a real tuner or a media folder, and never use port 9797.
