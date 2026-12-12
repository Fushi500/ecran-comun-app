# Test the menus in a browser

The desktop and Android apps load [the shared UI](../ui/). In a regular browser,
`?fake=<sample>` loads [sample devices](fake.js) in memory. Refresh to reset them.
The fixtures never connect to another device. They stay out of app packages.

## Automated checks

Run these commands from the repository root with Node.js and npm installed.

```sh
npm install --prefix crates/ec-app/ui-dev --no-package-lock --no-save playwright@1.65.2
crates/ec-app/ui-dev/node_modules/.bin/playwright install chromium
node crates/ec-app/ui-dev/workflows.cjs
```

If Chromium is already installed, skip the browser download and set `CHROMIUM`
to its executable path when running the last command.

[The tests](workflows.cjs) intercept page requests in Playwright and serve files
from this checkout. They exercise pairing, revoking access, display selection,
switching computers, the quick menu and the Android home page at several sizes.
They need no running app or web server. Check native dialogs, video and input on
a real device separately.

## Explore individual states

From the repository root, run `python3 crates/ec-app/ui-dev/serve.py`. Open a
sample below or replace the value after `?fake=` with one from the last column.

| Page | Example | More samples |
| --- | --- | --- |
| Desktop | [Connected computers](http://127.0.0.1:8765/ui/index.html?fake=window) | `down`, `saved`, `firstrun`, `host`, `mac`, `states`, `update` |
| Quick menu | [Three screens](http://127.0.0.1:8765/ui/quick.html?fake=quick) | `quick-one`, `quick-many`, `quick-error`, `quick-unreached` |
| Android phone | [Paired devices](http://127.0.0.1:8765/ui/home.html?fake=home) | `home-empty`, `home-many`, `home-saved`, `home-failed`, `home-update` |
| Android tablet | [Paired devices](http://127.0.0.1:8765/ui/home.html?fake=tablet) | `tablet-many`, `tablet-update` |

For a saved-layout check, open `home-saved`, choose **Extend** for Mac mini,
then **Open saved layout**. The saved target remains Desk Linux, display 3.
Only `home-update` and `tablet-update` simulate Android builds with an update
service. The other Android samples simulate a manual APK check and download. No request goes to GitHub.
