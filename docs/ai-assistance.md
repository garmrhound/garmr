# AI assistance in contributions

You may use AI tools to write code, tests and docs for Garmr. Much of Garmr itself is written with Claude Code. Gemini, through Google's Antigravity, also contributes, mostly milestone 17 (the MCP gateway) and second-opinion review comments; its commits carry the trailer `Assisted-by: Gemini (Antigravity)`. These rules apply to every contribution, whoever or whatever wrote it.

## The rules

1. **Disclose it.** If an AI tool wrote or substantially shaped part of your change, say so in the pull request description. Name the tool, and say which parts it helped with. A `Co-Authored-By:` trailer naming the tool is welcome, but it doesn't replace the note in the pull request. You don't need to mention autocomplete of a line or two, or a spelling check.
2. **You are responsible for every line.** The pull request is yours, not the tool's. Reviewers will ask you about the code, and "the AI wrote it" is not an answer.
3. **Understand it.** Be able to explain what each part does and why it is there. If you can't, cut it or learn it before you open the pull request.
4. **Test it.** Run the tests and checks in [CONTRIBUTING.md](../CONTRIBUTING.md#running-the-checks) yourself. Tests come first, as for any change. Check that a generated test fails without your change: a test that can't fail proves nothing.
5. **The DCO still applies.** Your `Signed-off-by` certifies that you have the right to submit the change under Apache-2.0. Don't submit output you have reason to think copies code under an incompatible licence.

## Things to watch for

AI tools make mistakes that are easy to miss in review. Check these before you submit:

- **Invented facts.** Prices, model names, API fields and headers must come from the provider's own documentation, never from a model's memory. Catalog prices come from the provider's pricing page.
- **Invented APIs.** Crate functions and options that don't exist, or that exist in another version.
- **Weakened tests.** A test changed to match wrong behaviour, rather than the code fixed.
- **Secrets and personal data.** Never paste a real key, token, prompt or log with personal data into an AI tool, an issue or a pull request.
- **Size.** Large, generated changes are hard to review. Split them into steps that each make sense alone.

## Reviews

Maintainers may also use AI tools to help review. A maintainer still reads and decides on every pull request. An automated review is advice, not approval.

Pull requests that look generated and unchecked (code the author can't explain, tests that don't run, made-up references) may be closed without a full review.
