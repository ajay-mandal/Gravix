# Gravix Phase 5: browser extension design

What the browser extension looks like and how it behaves, for work packages 5.3 to 5.6 of
`MIGRATION_PLAN.md`. It follows the takeover design in that plan's §4.5 and lists, in §7, what
the protocol in §4.4 is missing for this design.

The screens are in the Penpot file "New File 1", page **08 Browser extension** (designed
2027-01-02). They are drawn for **Chrome and Firefox**, the two browsers to build and release first (decided
2027-01-02). Edge, Brave, Vivaldi and Opera come later, from the Chrome build (`MIGRATION_PLAN.md`
D4 and §3).
Sample data is neutral (videos.example.org, the Sintel trailer, an Ubuntu image).

The extension uses the desktop app's design: the comet icon, the cobalt accent (#2F5BFF light,
#7994FF dark, #4567F0 for dark primary buttons) and the same colour tokens (Penpot page 02). The
popup follows the system's light or dark mode.

## 1. What it does

| Job | Behaviour |
|---|---|
| Take over file downloads | A click on a file type listed in Gravix is cancelled in the browser and sent to Gravix with the link, referrer, cookies and request headers. Gravix opens its Add download window (Penpot page 04, "2 a file"). |
| Find videos and audio | The toolbar badge counts the media found on the current tab; the popup lists it. |
| Button on playing videos | While a video plays, a "Download video" button appears at the bottom right of the page. Clicking it opens Gravix's Add download window for video, where the user picks the quality (page 04, "3 a video, choose format"). |
| Right-click | "Download link with Gravix" on a link; "Download video with Gravix" on a video or audio element. |

The button on playing videos is the user's decision (2027-01-02). It brings back, as an in-page
button, the floating video window that `MIGRATION_PLAN.md` §3 had moved into the popup. The popup
list stays.

## 2. Toolbar button

| State | Icon | Badge |
|---|---|---|
| Normal | Comet | none |
| Media found | Comet | the count, blue |
| Sent to Gravix | Comet | ✓, green, for 2 seconds |
| Can't reach Gravix | Comet | !, red |
| Turned off | Grey comet | none |

- At 16 px the comet's dashed tail is drawn as solid streaks, because the dashes blur at that size.
  From 32 px up it is the full comet. Icons are needed at 16, 32, 48 (extensions page) and 128
  (store and install prompt).
- The browser draws the badge; the extension sets its text and colour.

## 3. Popup

360 px wide (both browsers allow up to 800 × 600). From top to bottom:
- **Header:** the icon, "Gravix", and a status line with a dot: "Connected to Gravix",
  "Off: downloads stay in Chrome", "Can't reach Gravix", or "Opening Gravix…" with a spinner.
- **"Send downloads to Gravix"** switch.
- **Body:** depends on the state.
- **Footer:** "Open Gravix" and "Settings in Gravix".

| State | Body |
|---|---|
| Media found | "On this page" with a count, then one row per item: type icon, title, a detail line ("Playing now, 0:52", "Video file, MP4, 186 MB"), and a Download button. The playing video is first and highlighted. Below the list, a checkbox: "Show a download button on playing videos". |
| Connected, nothing found | "Nothing to download on this page yet. Play a video here and it shows up in this list. File links you click go straight to Gravix." |
| Turned off | The switch is off. "Downloads stay in Chrome. Turn this on to send file links and videos to Gravix again." |
| Opening Gravix | "Starting Gravix. It opens in the background. Your download goes to it as soon as it's ready." No footer. |
| Can't reach Gravix | "Gravix isn't answering. If Gravix isn't installed, get it first. If it is, open Gravix, then Settings › Browser › Repair connection." Buttons: Get Gravix, Try again. No footer. |
| No access to this site | "Gravix can't see this site. Allow access so file links and videos on this site reach Gravix. Cookies and headers go only to the Gravix app on this computer." Buttons: Only this site, Allow on all sites. |

- Use the browser's own name ("Chrome", "Firefox") in the wording.
- File types, blocked sites and the minimum video size are set in Gravix's Settings › Browser and
  pushed to the extension. The extension has no options page of its own.

## 4. Button on playing videos

- **When it shows:** at the bottom right of the page's viewport, 20 px from the edges, while a
  video plays and "Send downloads to Gravix" is on.
- **When it doesn't show:**
  - in full screen
  - on sites the extension has no access to
  - when sending is off
  - when the user turned the buttons off

  In all of these cases the popup list still works.
- **Its states:**
  - Normal: the icon and "Download video", then a × button.
  - On hover: a second line adds the video's title: "Sintel, 4K trailer. Pick the quality next."
  - After a click: "Opening in Gravix…" with a spinner, until Gravix's window is open.
  - Then "Sent to Gravix" with a green check, fading after 2 seconds.
- **The × menu:** "Hide for this video", "Don't show on this site", "Turn off video buttons".
  These choices are kept in the browser's extension storage, not in Gravix. The last one also
  clears the popup's checkbox.
- **Clicking it** sends the page address and title to Gravix. Gravix resolves the formats with
  yt-dlp and opens Add download for video, with "Sent from Chrome" under the title.
- **Implementation:** the button is a content script on every page the extension can see. It
  listens for media `play` events and keeps its styles separate from the page's (a shadow root).

## 5. Other screens

**Right-click menus:** each menu has one Gravix item, with the icon, at the top level. A link gets
"Download link with Gravix"; a video or audio element gets "Download video with Gravix". Both work
even when sending is off. "Download all links with Gravix" on the page itself is planned (WP 5.8).

**Clicking a file link:**
- The Add download window shows "Sent from Chrome, with the site's cookies", and the toolbar badge
  shows ✓.
- Some downloads can't leave the browser, as `MIGRATION_PLAN.md` §4.5 explains: `blob:` and
  `data:` links, and files returned after a form is submitted. The browser downloads these as
  usual, and the extension shows a system notification once per site: "This download stayed in
  Chrome. report-2026.csv was made by the page, so Gravix can't take it over. Chrome is
  downloading it." This needs the `notifications` permission.
- Downloads of file types not listed in Gravix stay in the browser with no notification.

**After install:** the extension opens a welcome tab once, with three checks:
1. **Pin Gravix to the toolbar.** Chrome can detect whether it's pinned (Chrome 130+). In Firefox
   the tab only explains how.
2. **Connect to the Gravix app.** It shows the app's version.
3. **Let Gravix see the sites you visit.** Granted at install in Chrome. In Firefox it is an
   "Allow on all sites" button.

A box then says what the extension sends: "The link, the page address, and the cookies and
request headers a download needs. They go only to the Gravix app on this computer, never to a
server."

## 6. Chrome and Firefox differences

| | Chrome | Firefox |
|---|---|---|
| Site access | Granted in the install prompt. Users can limit it later from the extensions menu. | Listed in the install prompt since Firefox 127, but users can turn it off later. The welcome tab and the popup ask again when it is missing. |
| Pinning | Extensions menu, then the pin. `action.getUserSettings().isOnToolbar` tells whether it is pinned (Chrome 130+). | Extensions button, then the gear, then Pin to Toolbar. There is no way to check. |
| Private windows | Off unless the user turns on "Allow in Incognito". | Off unless the user turns on "Run in Private Windows". |
| Connection to Gravix | Native messaging through the helper that Gravix registers for each browser (WP 5.2). | Same. Settings › Browser › Repair connection fixes it for both. |

## 7. Protocol and backend gaps

The design needs these. Settle them before WP 5.3 and 5.4.

- **The on/off switch.** The app sends `enabled` in `config`, but no message lets the extension
  change it. Either keep the switch in the browser's storage or add an extension → app message
  such as `setEnabled{enabled}`.
- **The "Sent to Gravix" check.** The app sends no reply when it takes a link. Either add a reply
  such as `accepted{requestId}`, or show the check once the message is delivered to the helper.
- **Media list fields.** `mediaList.items[]` needs at least an id, a title, a kind (video, audio or
  stream) and the size when known. Quality choice stays in Gravix.
- **The video button's message.** It sends the page address and the tab title, like `media{...}`.
  Gravix's intake (WP 5.6) must open Add download for video from it, running yt-dlp on the page
  address.
- **Repair connection.** The popup and the welcome tab point to Settings › Browser › Repair
  connection (WP 5.2). That tab is still marked Planned in the desktop design.
- **Store review.** A button on every playing video makes the Chrome Web Store's rules on
  downloading from some video sites more relevant (`MIGRATION_PLAN.md` §10). Read them before
  submitting.

## 8. Not designed yet

- Edge, Brave, Vivaldi and Opera, which come after Chrome and Firefox
- Windows browser frames and menus (the popup is the same)
- "Download all links"
- The store listings and their screenshots
- The desktop app's Settings › Browser tab, which is still Planned

Safari is out of scope (D5).

## Sources

- MDN, `host_permissions`: https://developer.mozilla.org/docs/Mozilla/Add-ons/WebExtensions/manifest.json/host_permissions
- MDN, `optional_host_permissions`: https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/optional_host_permissions
- MDN, popups: https://developer.mozilla.org/docs/Mozilla/Add-ons/WebExtensions/Popups
- Chrome, `chrome.action`: https://developer.chrome.com/docs/extensions/reference/api/action
