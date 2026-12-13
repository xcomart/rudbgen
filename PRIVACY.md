# rudbgen Privacy Policy

Effective date: December 14, 2026

rudbgen is an open-source desktop application maintained by Dennis Soungjin Park
([xcomart](https://github.com/xcomart)). This policy covers every build of
rudbgen: the releases on GitHub, the packages installed through the Windows
Package Manager (winget) or the Homebrew tap, and copies built from this
repository's source.

## Summary

- **rudbgen collects no information.** There is no telemetry, no usage
  statistics, no crash reporting, no advertising, no account and no sign-in.
- **Nothing is sent to the developer.** The project runs no server, and no data
  about you, your computer, your databases or your templates ever reaches it.
- **What rudbgen saves stays on your computer**: settings and connection
  profiles in a configuration directory, passwords in the operating system's
  credential store.
- **rudbgen connects only to** the databases and SSH hosts you configure,
  GitHub to check for and download updates, and Maven Central when you ask it
  to download a JDBC driver.

## Information the developer collects

None. rudbgen does not collect, transmit, sell or share personal information,
usage data, device identifiers or the contents of your databases. It contains
no analytics or tracking code, and no third party processes data on the
developer's behalf.

## What rudbgen stores on your computer

rudbgen keeps its data in one configuration directory:

| Platform | Directory |
|:---|:---|
| Windows | `%APPDATA%\rudbgen\config` |
| macOS | `~/Library/Application Support/rudbgen` |
| Linux | `~/.config/rudbgen` (or `$XDG_CONFIG_HOME/rudbgen`) |

| Entry | What it holds |
|:---|:---|
| `settings.json` | Interface settings: theme, language, fonts, window state, JVM options, and the release you chose to ignore in the update dialog |
| `connections.json` | Saved connections: name, JDBC URL, user name, driver, the schemas you selected, SSH tunnel and jump host settings (host, port, user name, authentication method and private key path), and each connection's generation settings (ticked templates, output directory, author, custom variables) |
| `drivers.json`, `drivers/` | JDBC driver definitions and driver JAR files |
| `template-sets.json`, `abbreviations.json`, `templates/` | Template sets, abbreviation rules and your template files |
| `dialects/`, `themes/`, `editor-themes/` | Dialect profiles and theme files |
| `known_hosts` | Host keys of the SSH servers you have accepted |
| `sample_h2.db.mv.db` | The bundled sample database, copied on first run |

**Passwords are never written to these files.** Database metadata — the names,
columns, keys, indexes and comments rudbgen reads from a database — is held in
memory while you work and is not saved anywhere except in the source files you
generate, which are written to the output directory you choose.

rudbgen writes no log files. Diagnostic messages go to the standard error
stream of the process only, and credentials embedded in a JDBC URL are masked
out of them.

## Passwords and the credential store

When **Remember password** is ticked for a connection, rudbgen saves the
database password, the SSH tunnel's password or key passphrase, and each jump
host's secret in the operating system's credential store, under the service
name `rudbgen`:

| Platform | Store |
|:---|:---|
| Windows | Credential Manager |
| macOS | Keychain |
| Linux | the freedesktop Secret Service (GNOME Keyring, KWallet, …) |

The operating system protects these entries with your own login. When the
option is unticked, nothing is saved and any entry the connection had is
removed. When no credential store is available, rudbgen does not save secrets
at all and asks for them when they are needed; it never falls back to writing
them to disk.

For SSH, rudbgen stores only the *path* of a private key file and reads the key
when it connects. With SSH agent authentication the key never leaves the agent.

## Importing from jdbgen

The import wizard reads jdbgen's `config.json` from your computer, read-only,
and leaves it unchanged. It asks for jdbgen's master password once, uses it in
memory to decrypt that file, and discards it: the master password is never
saved, logged or transmitted. Imported passwords go to the credential store
described above, and everything else to the configuration directory.

## Network connections

rudbgen makes network connections only in these cases:

| Destination | When | What is sent |
|:---|:---|:---|
| The database servers, SSH bastions and jump hosts you configure | When you connect | Your credentials and the queries rudbgen needs to read metadata, directly between your computer and those servers |
| GitHub (`api.github.com`, `github.com` and GitHub's release download servers) | Once per launch, and when you choose **Check for updates** | A request for the latest release, identified only by the `User-Agent` header `rudbgen/<version>` |
| GitHub release download servers | When you choose **Update and restart** | A request for the release file built for your platform and its published checksum |
| Maven Central (`repo1.maven.org`) | Only when you download a driver in the driver manager | A request for the driver JAR and its `.sha1` checksum |

No request carries an identifier, your settings, your connection details or
anything read from a database. As with any request on the internet, GitHub and
Maven Central receive your IP address and handle it under their own privacy
statements: the [GitHub General Privacy
Statement](https://docs.github.com/site-policy/privacy-policies/github-general-privacy-statement)
and [Sonatype's privacy policy](https://www.sonatype.com/privacy-policy). The
developer receives none of it.

JDBC drivers are third-party software that rudbgen loads to talk to your
database. They connect to the database you configure, and their behavior is
the responsibility of their vendors. Links in the application, such as the user
guide or a release page, open in your web browser.

Package managers you install rudbgen with, such as winget or Homebrew, contact
their own services under their own privacy terms.

## Retention and deletion

Everything rudbgen stores stays on your computer until you delete it.

- Deleting a connection in rudbgen removes it from `connections.json` and
  removes its entries from the credential store.
- Uninstalling rudbgen removes the program but deliberately keeps your
  configuration directory and credential entries, so a reinstall finds your
  connections and templates again.
- To remove everything, delete the configuration directory listed above and
  the credential entries under the service name `rudbgen` (Credential Manager →
  Windows Credentials on Windows, Keychain Access on macOS, or your desktop's
  keyring manager on Linux).

Because the developer receives no data, there is nothing to request, export or
delete from the developer.

## Children

rudbgen is a developer tool and is not directed at children. It collects no
information from anyone.

## Changes to this policy

Changes to this policy are published in this file, and its history is visible
in the repository. The effective date above changes with each revision.

## Contact

Questions about this policy can be asked in the project's [issue
tracker](https://github.com/xcomart/rudbgen/issues).
