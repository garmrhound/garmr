# The README's demo recording (assets/demo.gif), made with VHS
# (https://github.com/charmbracelet/vhs): a recording of scripts/demo.sh as
# it runs, nothing typed into it and nothing edited afterwards, so every
# line on screen is the output that tests/it/stub_upstream/demo.rs checks
# in CI. It runs against scripts/stub-upstream.py, a fake provider: no real
# API, no key, no cost. Until it is re-recorded, assets/demo.gif is still the
# earlier two-beat recording, not this tape's. Re-record it from the
# repository root with VHS 0.9.0 or later (Wait arrived in 0.9.0); the
# commit that adds the GIF names the exact VHS version it was recorded with:
#
#   cargo build --release && vhs scripts/demo.tape
#
# or on a GitHub runner with .github/workflows/demo-recording.yml (started by
# hand, or by a push to the demo-recording branch), which uploads the GIF as a
# run artifact for whoever commits it.
#
# Needs what scripts/demo.sh needs (python3 3.11 or later, curl, openssl,
# port 8080 free). DEMO_PAUSE spaces the five beats out for a viewer.

Output assets/demo.gif

Require python3
Require curl
Require openssl

Set Shell "bash"
Set FontSize 14
Set Width 1280
Set Height 720
Set Padding 16
Set Framerate 12
Set TypingSpeed 25ms

Type "DEMO_PAUSE=4 scripts/demo.sh"
Enter
# The run's last line (the end card's second caption, held 2 s with the
# cursor on it), however long the start or the burst takes; a failed run
# never prints it, so the recording fails rather than showing a FAIL.
# Wait+Line, not Wait+Screen: VHS 0.12.1's Screen reads the buffer's first
# rows, scrollback included, so once the output scrolls it never changes.
Wait+Line@180s /lists what it doesn't do yet/
Sleep 4s
