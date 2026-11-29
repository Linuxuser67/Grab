# Grab

<p align="center">
  <a href="https://flatpark.org/apps/io.github.linuxuser67.Grab/"><img src="assets/badges/get-it-on-flatpark.svg" alt="Get it on FlatPark" height="56"></a>
  <a href="https://github.com/Linuxuser67/Grab/releases/latest"><img src="assets/badges/github-releases.svg" alt="Download the latest stable release from GitHub" height="56"></a>
</p>

**A download manager for GNOME.**

Download files, videos, music, image galleries, torrents, and live streams from one focused app.

![Grab showing active downloads and a live recording](screenshots/dark-live.png)

## What you can do

- **Download faster** — download large files efficiently and resume interrupted downloads.
- **Save videos and music** — use [yt-dlp](https://github.com/yt-dlp/yt-dlp) to extract media from supported websites.
- **Download galleries** — use [gallery-dl](https://codeberg.org/mikf/gallery-dl) to save images and collections from supported sites.
- **Manage torrents** — add magnet links or torrent files, choose the files you need, and control seeding.
- **Record live streams** — capture streams while they are still broadcasting.
- **Send downloads from your browser** — use the companion extension with Firefox and Chromium-based browsers.
- **Stay in your flow** — a clean, keyboard-friendly interface made for the GNOME desktop.

## Supported websites

Grab integrates two upstream extractors for broad website support:

- **Video and audio:** [yt-dlp](https://github.com/yt-dlp/yt-dlp) — see its [supported sites list](https://github.com/yt-dlp/yt-dlp/blob/master/supportedsites.md).
- **Image galleries and collections:** [gallery-dl](https://codeberg.org/mikf/gallery-dl) — see its [supported sites list](https://github.com/mikf/gallery-dl/blob/master/docs/supportedsites.md).

These lists are maintained by the upstream projects and can change over time. A site appearing in a list does not guarantee that every URL or feature will work; website changes, authentication requirements, and access restrictions can affect availability.

## Browser-supplied captions

When the browser extension sends a media URL with caption tracks, Grab keeps those caption URLs and request headers in memory for that queue item. They are not written to the persistent download queue. After restarting Grab, a queued or interrupted media download can be restored, but its browser-supplied caption candidates cannot. Send the media from the browser extension again to hand off those captions.

## Screenshots

| Downloads | Torrents |
|---|---|
| ![Active downloads](screenshots/dark-downloads.png) | ![Torrent download](screenshots/dark-torrent.png) |

![Add a download and choose a media format](screenshots/dark-new-download.png)

## Get Grab

[Browse the latest releases](https://github.com/Linuxuser67/Grab/releases)

Send browser downloads straight to Grab with the [Grab browser extension](https://github.com/Linuxuser67/Grab-browser-extension).
