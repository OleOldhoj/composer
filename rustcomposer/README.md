# RustComposer

A `composer install` for PHP projects, written in Rust. It reads the same `composer.json` and `composer.lock` and writes the same `vendor/`, so PHP cannot tell the difference. It also checks your project and your live website for security problems.

Unofficial. Not affiliated with or endorsed by the Composer project. Composer itself (MIT, by Nils Adermann, Jordi Boggiano and contributors) is the source this port follows, and the parts of it that are copied (`ClassLoader.php`, `InstalledVersions.php`, the bin proxy templates) keep their MIT license in `assets/LICENSE`.

## What it does

- **Installs the same `vendor/`.** `diff -rq` against a real Composer 2.10 install shows 0 differences for Laravel (109 packages) and Symfony (132 packages), for plain installs, `--no-dev -o`, `dump-autoload -o` and `dump-autoload -a`.
- **Is faster.** Downloads run in parallel, slowest packages first. Each package is unpacked once into a global store and copied into `vendor/` as a reflink, or as a hardlink if you ask for one. An install with nothing to change takes under 0.1 s.
- **Checks security on every install**, in the background: Packagist security advisories, abandoned packages, and your live website (if you give it): is `.env`, `.git`, `composer.lock`, `laravel.log` or phpinfo public?
- **`rustcomposer check`** adds secrets in the code (AWS keys, private keys, tokens, a committed `.env`) and PHPStan, then gives a score out of 100.
- **`rustcomposer recommend`** suggests a better `composer.json`: drop polyfills your PHP version no longer needs, move dev tools out of `require`, turn on the optimized autoloader, replace abandoned packages.
- **`rustcomposer report`** writes `rustcomposer-report.html`, one file with no outside requests: install timeline, dependency graph ("why is this package here?"), a size map of `vendor/`, findings and the recommended diff.
- **E-mail reports and alerts** if you want them. They are double opt-in and only a summary is sent (see below).

![RustComposer report](docs/report.webp)

## Speed

Wall time in seconds, median of runs on a busy 8-core server with XFS, against Composer 2.10.2:

| Project | Case | Composer | RustComposer | Faster |
|---|---|---:|---:|---:|
| Laravel, 109 packages | cold (empty cache) | 8.6 | 5.0 | 1.7x |
| Laravel | warm (cache filled, no vendor/) | 8.7 | 1.5 | 5.8x |
| Laravel | nothing changed | 3.3 | 0.08 | 44x |
| Symfony, 132 packages | cold | 8.2 | 5.5 | 1.5x |
| Symfony | warm | 4.2 | 1.9 | 2.3x |
| Symfony | nothing changed | 2.3 | 0.08 | 28x |

`dump-autoload` uses about 0.35 s of CPU where Composer uses 2.7 s. Cold installs are mostly network-bound. Run the numbers yourself with `bench/bench.py`.

## Install and use

```sh
cargo build --release
cd your-php-project
rustcomposer install            # or: install --no-dev -o
rustcomposer check
rustcomposer report             # opens nothing; writes rustcomposer-report.html
```

RustComposer installs from an existing `composer.lock`. It does not resolve versions: keep using `composer update` / `composer require` to change the lock file.

Not supported yet: a custom `vendor-dir` or `target-dir` (it stops and tells you), and Composer plugins and scripts (they are not run).

## Settings in composer.json

`rustcomposer setup` asks the questions and saves the answers here:

```json
"extra": {
    "rustcomposer": {
        "email": "you@example.com",
        "website": "https://example.com",
        "free-security-scan-trial": false,
        "report": "weekly",
        "security-alerts": "immediately",
        "checks": ["advisories", "website", "secrets", "phpstan"],
        "recommend-composer-json": true
    }
}
```

- `report`: `every-install`, `daily`, `weekly`, `monthly` or `off`. The full report is mailed after `rustcomposer check`.
- `security-alerts`: `immediately`, `daily`, `weekly` or `off`. Only new critical or high findings trigger an alert.
- `free-security-scan-trial`: `true` lets RustMigrate contact you about a free manual security scan of `website`. Off unless you set it.

## E-mail, and why it cannot be used for spam

Mail is sent by rustmigrate.com from `alerts.rustmigrate.com` (SPF, DKIM and DMARC set up).

- The first mail only asks the address to confirm. Nothing else is sent until someone presses the confirm button on the page. Opening the link is not enough, so mail scanners cannot confirm it.
- At most one confirmation mail per address and project per day, and five sign-ups per IP address per day.
- Reports go only to the confirmed address, at most one per hour and four per day per project.
- The text is a fixed template. RustComposer sends titles, locations, fixes and the score, never your code.
- Every mail has a one-click unsubscribe link (`List-Unsubscribe`). Bounced and complaining addresses are blocked by Amazon SES.
- The key that allows sending is made on your machine and kept in `~/.cache/rustcomposer/mail/`, not in `composer.json`. The server stores only its SHA-256 hash.

Set `RUSTCOMPOSER_NO_MAIL=1` to never send anything.

## Environment variables

| Variable | Meaning |
|---|---|
| `RUSTCOMPOSER_HOME` | store, cache and reports folder (default `~/.cache/rustcomposer`) |
| `RUSTCOMPOSER_JOBS` | parallel downloads (default 32) |
| `RUSTCOMPOSER_LINK_MODE` | `clone` (default) or `hardlink` |
| `RUSTCOMPOSER_NO_MAIL` | set to send no mail at all |
| `RUSTCOMPOSER_TRACE` | print phase timings |

## How it was built

Read the commits on this branch from the first one: each step is one commit (project model, store and downloads, class map scanner, autoload files, installed.json/php, bin proxies, platform check, then speed work, checks, report and e-mail). Every step was compared byte for byte with real Composer output before the next one.

Made by [RustMigrate](https://rustmigrate.com), who move PHP sites to Rust.
