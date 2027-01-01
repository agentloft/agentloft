# Changelog

What changed in each release, for the people who use Agentloft: the app shows
a release's section when it offers the update. Add a line under "Unreleased"
with the change itself, and rename that heading to the version when releasing
(the release fails without a section for its version).

## 0.0.22

- **Files you can click:** agents are now told to write every file they mention as a link, so you no longer have to ask for one. A click opens the file in the side panel.
- Links to a folder show it in Finder, and links to files with spaces in their names open. Both did nothing before.
- **Updating shows how far it is:** after "Update now" the notice stays, with the download's progress, then unpacking, installing and restarting. It used to disappear, and Agentloft restarted a few seconds later without a word. Settings ▸ About shows the same. You'll see it from the next update on.

## 0.0.21

- **OpenCode takes messages while it works:** "Send now" on a queued message, or Ctrl+Enter (⌘↩ on a Mac), puts it into the running turn instead of waiting for the turn to end. With an OpenCode version that can't do this yet, it gets the message as soon as it's done with the last one.
- **On Windows:** a page on your computer opens in the browser tab by its path (`C:\work\page.html`), for you and for agents; it used to be refused.

## 0.0.20

- **Agents get through web pages in fewer steps:** they can send a whole form in one go, and every click or key press tells them what it changed, so they no longer look at the page again after each one. A form of about 20 steps took a quarter less of the model's time in our test, with half as much text to read.
- **Agents click what they mean:** they can name the row or card a button is in. When several things match, or something covers the button or field, they are told so instead of clicking or typing in the wrong place.
- What is in password fields is kept out of everything an agent is told about a page.
- **Much less memory with pictures:** Agentloft no longer keeps every screenshot and image it has shown at full size until you quit. A thread with 120 screenshots took between a fifth and a tenth of the memory in our tests. Pictures still open at full size.
- **Less work while agents run:** with a long list of threads, the window needs about a fifth of the processor time while a turn runs, and about half while a reply is being written.
- **Long threads and search are faster:** sending a message no longer reads the whole conversation first, and searching your threads' messages is up to a hundred times faster on a large history. The first start after this update takes a moment longer, once.
- **Idle agents close by themselves** after an hour, which frees 100 to 300 MB each. The thread stays as it is, and your next message starts its agent again with the conversation. "Allow for this session" is asked again then. Agents with something running, waiting or scheduled stay open. Change the time, or turn it off, in Settings ▸ Threads.
- **A much smaller database:** Agentloft kept a record of every change it ever made, which nothing used and which could take more than half of the file. It keeps the latest 5,000 now. Your threads and messages are not touched. The first start after this update makes the file smaller.
- **Automatic worktree cleanup misses fewer:** a worktree several threads share is cleaned up once its work is merged and none of them is at work; it used to stay for good. One nothing was done in goes after a week without use. A message to any of those threads makes the worktree again.

## 0.0.19

- **Dictating to a thread on another computer** (SSH) uses the speech model and voice settings of the computer you are at. It used the other computer's before, and ended with "Choose a speech model first" if it had none.
- **On a Mac:** updates keep the permissions you gave Agentloft (folders, screen recording, notifications). macOS asks once more after updating to this version, and then remembers.

## 0.0.18

- **Other computers in the same window:** connecting to another computer over SSH no longer opens a second window. Its threads are listed in the sidebar with this computer's, each with an icon and the computer's name, and picking one shows it right there. Search, ⌘K, the Inbox and the Board cover every connected computer. Agentloft connects again at launch, until you disconnect in Settings ▸ Other computers.
- **Start a thread on any of them:** the new-thread picker has your computers at the top. Pick one (or press Tab) and it lists only that computer's projects; the thread runs there.
- **Name your computers:** give another computer a name of your own instead of its address, with the pencil in the new-thread picker or Rename in Settings ▸ Other computers.
- A new thread has the cursor in its message box: start typing right away.
- "Waiting on" under a reply stays one line when the agent runs a long script in the background, instead of showing the whole script.
- A public address through Cloudflare comes back at once when `cloudflared` stops by itself; sometimes it took a minute.
- **On Linux:** security fixes in the D-Bus library behind notifications and system dialogs.

## 0.0.17

- **Agents use the browser much faster:** filling in, selecting and clicking no longer pause for half a second after every step. On pages from your own computer or network, a step takes a few hundredths of a second, and a form filled in by a script is done in under a second instead of six. On websites the human-like mouse and typing stay, without the pauses.
- Agents go on with a page once its content is there, instead of waiting for every last picture and ad.
- **Browser tabs respond evenly:** a key or click made just after the page came to rest no longer waits behind a screenshot of it.
- **Browser tabs no longer stop responding** for up to 20 seconds when a page changes while you are still scrolling it.
- **On Windows:** connecting to a Windows computer over SSH works when the account there is an administrator; it used to end with "daemon closed the connection during handshake". Update Agentloft on that computer.

## 0.0.16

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
