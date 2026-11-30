# The README's demo recording (assets/demo.gif), made with VHS
# (https://github.com/charmbracelet/vhs): a recording of scripts/demo.sh as
# it runs, nothing typed into it and nothing edited afterwards, so every
# line on screen is the output that tests/it/stub_upstream/demo.rs checks
# in CI. It runs against scripts/stub-upstream.py, a fake provider: no real
# API, no key, no cost. Re-record it from the repository root:
#
#   cargo build --release && vhs scripts/demo.tape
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
Sleep 40s
