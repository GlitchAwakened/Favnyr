# Native Linux file picker

Needs XDG Desktop Portal **1.18 or later**, the first version that lets a
configuration file choose a backend. Below that, a backend was chosen by the
desktop it declared itself for, which this one deliberately does not do, and
no setting here can reach it. `xdg-desktop-portal --version` answers, though
the program usually sits outside the command search path: `rpm -q` or
`dpkg -l xdg-desktop-portal` is easier to ask.

Install a native Favnyr package, then enable **Settings > General > System
file picker**. Applications that request a file dialog through XDG Desktop
Portal then use Favnyr. Disable the setting before uninstalling, to restore
your previous picker.

## Applying the change

XDG Desktop Portal reads its configuration when it starts, so a change only
takes effect once it has restarted. Restarting that one service is enough:

```bash
systemctl --user restart xdg-desktop-portal
```

If your session does not manage the portal through systemd, or if dialogs
still come from the previous picker afterwards, log out of your desktop
session and log back in. That restarts everything the portal depends on and
always applies the change.

The setting copies the effective portal configuration and changes only the
`FileChooser` preference. Disabling restores the previous user configuration.
Automatic setup requires an existing portal configuration and protects it from
overwrites if it is ambiguous, managed elsewhere or edited during activation.

## Why the setting copies the whole configuration

Up to XDG Desktop Portal 1.21.0, the first configuration file found was read
as a whole and lower-precedence files were ignored. Writing a file that held
the `FileChooser` preference alone would therefore drop every other preference
your desktop declares, such as which backend opens a password wallet or shows
a notification. The copy keeps them, and changes one line in it.

Since 1.21.1, a file that does not mention an interface no longer hides the
next file in line for that interface, so the preference can stand on its own.
The setting still copies, which stays correct on every version; the copy is
what makes it safe on the older ones.

The copy lives in your own configuration directory, so it takes precedence
over the one your desktop installed for as long as the picker stays enabled.
A desktop update that changes those preferences will not reach you meanwhile.
Disabling the picker removes the copy and hands the choice back to your
desktop.

## Packaging and portable builds

Build with `--features xdg-portal-filechooser-backend` and install both files:

| File | Role | Destination with prefix `/usr` |
| --- | --- | --- |
| `favnyr.portal` | Advertises the FileChooser backend to XDG Desktop Portal | `/usr/share/xdg-desktop-portal/portals/favnyr.portal` |
| `org.freedesktop.impl.portal.desktop.favnyr.service` | Tells session D-Bus how to launch the picker on demand | `/usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.favnyr.service` |

The package leaves portal selection to the user's configuration. A wildcard
preference can select any installed compatible backend. The picker runs with
the user's permissions and exits after 30 seconds without a pending request.

The native Linux tarball includes the backend and both files. When installing
it manually, put the files in directories searched by the portal and session
bus, and set `Exec` to the stable absolute path to `favnyr` followed by
`--portal-filechooser`. The Settings checkbox requires an executable path
without spaces. Extracting the archive alone does not register the picker.

If configuring `portals.conf` manually, set
`org.freedesktop.impl.portal.FileChooser=favnyr` under `[preferred]`. On
XDG Desktop Portal 1.21.1 and later that one line is enough, and the
preferences your desktop declares for every other interface still apply. On
earlier versions the file is read as a whole, so it must also carry those
preferences: copy your desktop's own file and add the line to it.

Never write a `default` key in a file of your own. It answers for every
interface that file does not name, which stops the search before your
desktop's preferences are ever consulted.

### Example: a tarball extracted under `/opt`

With the binary at `/opt/favnyr/favnyr`, the two declarations become the
following. Only the `Exec` line differs from the packaged versions, and only
this file needs editing.

`/usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.favnyr.service`

```ini
[D-BUS Service]
Name=org.freedesktop.impl.portal.desktop.favnyr
Exec=/opt/favnyr/favnyr --portal-filechooser
```

`/usr/share/xdg-desktop-portal/portals/favnyr.portal`, which needs no change

```ini
[portal]
DBusName=org.freedesktop.impl.portal.desktop.favnyr
Interfaces=org.freedesktop.impl.portal.FileChooser;
UseIn=
```

Both files are inert on their own: the first tells the session bus what to
launch if the picker is ever asked for, the second tells the portal that this
backend exists. Neither selects it. Nothing starts until a configuration names
`favnyr`, which the Settings checkbox writes, or you write by hand:

`~/.config/xdg-desktop-portal/portals.conf`

```ini
[preferred]
org.freedesktop.impl.portal.FileChooser=favnyr
```

On 1.21.1 and later this is the whole of it, whether or not your desktop ships
a configuration of its own: every interface this file does not name is
answered by the next file in line, which is your desktop's.

On an earlier version, and only then, copy your desktop's file here first and
add the line to its `[preferred]` section, so its other preferences survive.
Keep the name it carries, which may start with a desktop prefix, for example
`kde-portals.conf`: within one directory such a name takes precedence over the
plain `portals.conf`.
