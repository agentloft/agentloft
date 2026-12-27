# Changelog

What changed in each release, for the people who use Agentloft: the app shows
a release's section when it offers the update. Add a line under "Unreleased"
with the change itself, and rename that heading to the version when releasing
(the release fails without a section for its version).

## Unreleased

- **Codex:** questions asked with Codex's async user-input tool now open the interactive question card (and stay open to answer even after the turn finishes).
- **Inline HTML views:** streamed views now render immediately when opened instead of stalling on "Drawing…", ACP agents' views open cleanly on web and mobile, and macOS views allow CDN fetches/images and refresh after external scripts load.
- **On a phone:** message copy buttons stay visible without hover, fallback clipboard copy works cleanly on iOS Safari, and threads with huge tool outputs open instead of spinning forever.

## 0.0.15

- **On Windows:** screenshots and other pictures Antigravity looks at are shown instead of empty boxes, also in threads you already have.
- Suggested next messages use Claude Code's own suggestions when it has one, and now also work with Antigravity and Kiro.
- A suggested next message answers the agent's question instead of sometimes repeating it back to you.

## 0.0.14

- **Updates:** Agentloft now tells you when a new version is out and shows what changed. Update right away, later, or skip that version; Settings ▸ About can also install updates automatically or turn the checks off.
- **On a phone:** the agent's suggested next message has a **Use** button, since there is no Tab key to accept it with.
- **On a phone:** tapping, or pressing and holding, in the message box no longer hides the keyboard.
- **On a phone:** Paste works where the browser won't let Agentloft read the clipboard (as on the website): it asks you to paste into a box instead of doing nothing.
- **In a browser:** copying over plain HTTP on your own network works; it used to freeze the page.
- **On Windows:** a terminal window no longer flashes by when you switch threads.

## 0.0.13

- Long project and branch names in a thread's header are shortened instead of being drawn over each other.
- Agents can ask for passwords and API keys in a masked prompt; the value never enters the chat.
- Connecting to a Windows computer over SSH works, along with other Windows fixes.
