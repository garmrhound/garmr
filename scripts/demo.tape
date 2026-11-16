# The README's demo recording (assets/demo.gif), made with VHS
# (https://github.com/charmbracelet/vhs). It runs against
# scripts/stub-upstream.py, a fake provider: no real API, no key, no cost.
# Re-record it from the repository root:
#
#   cargo build --release && vhs scripts/demo.tape
#
# Needs python3, curl and openssl, and ports 8080 and 8099 free. Garmr runs
# in ephemeral mode with a pinned dev key and a $0.05 daily cap, so the second
# request is refused. Everything it starts is stopped at the end.

Output assets/demo.gif

Require python3
Require curl
Require openssl

Set Shell "bash"
Set FontSize 14
Set Width 1280
Set Height 540
Set Padding 16
Set Framerate 12
Set TypingSpeed 25ms

Hide
Type `demo="$(mktemp -d)" && printf '[server]\nlisten_addr = "127.0.0.1:8080"\n\n[[providers]]\nslug = "anthropic"\nformat = "anthropic_messages"\nbase_url = "http://127.0.0.1:8099"\ncatalog = "anthropic"\n' > "$demo/garmr.toml"`
Enter
Type `python3 scripts/stub-upstream.py --port 8099 > "$demo/stub.log" 2>&1 & stub=$!`
Enter
Type `export PATH="$PWD/target/release:$PATH" GARMR_CONFIG="$demo/garmr.toml" GARMR_ALLOW_EPHEMERAL=1 GARMR_DEV_DAILY_USD=0.05`
Enter
Type `export KEY="sk-garmr-$(openssl rand -hex 32)" && export GARMR_DEV_KEY="$KEY"`
Enter
Type "clear"
Enter
Show

Type "# Garmr in front of a stub provider, with a $0.05 daily cap (logs to /dev/null)"
Enter
Type "garmr > /dev/null &"
Enter
Sleep 2s

Type "# One request: what it cost, and what is left today"
Enter
Type `curl -si localhost:8080/v1/messages -H "x-api-key: $KEY" \`
Enter
Type `  -H "anthropic-version: 2023-06-01" -H "content-type: application/json" \`
Enter
Type `  -d '{"model":"claude-haiku-5-5","max_tokens":64,"messages":[{"role":"user","content":"Hi"}]}' \`
Enter
Type `  | grep -iE '^(HTTP|x-garmr-(cost|budget))'`
Enter
Sleep 3s

Type "# A request that could cost more than is left is refused before it is sent"
Enter
Type `curl -si localhost:8080/v1/messages -H "x-api-key: $KEY" \`
Enter
Type `  -H "anthropic-version: 2023-06-01" -H "content-type: application/json" \`
Enter
Type `  -d '{"model":"claude-opus-5-5","max_tokens":32000,"messages":[{"role":"user","content":"Hi"}]}' \`
Enter
Type `  | grep -iE '^(HTTP|x-garmr-reason)|error'`
Enter
Sleep 5s

Hide
Type `kill %garmr; kill "$stub"; wait; rm -r "$demo"`
Enter
Sleep 1s
