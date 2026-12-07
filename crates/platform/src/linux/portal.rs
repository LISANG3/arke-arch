//! XDG Desktop Portal settings (accent color, reduced motion, metered network) and battery/power
//! hints on Linux.

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static REDUCED_MOTION: AtomicBool = AtomicBool::new(false);
/// Packed `0x01RRGGBB` when known, `0` when unknown.
static ACCENT_PACKED: AtomicU32 = AtomicU32::new(0);
static REFRESHING: AtomicBool = AtomicBool::new(false);
static LAST_REFRESH_MS: AtomicU64 = AtomicU64::new(0);

/// Minimum interval between portal queries so rapid window focus changes never spam D-Bus.
const REFRESH_COOLDOWN_MS: u64 = 2000;

fn now_ms() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

/// Schedules a non-blocking refresh of desktop preferences from `org.freedesktop.portal.Settings`.
///
/// Safe to call from the UI thread (at startup and on window activation): queries run on a
/// background thread, debounced and deduplicated so the UI never blocks on D-Bus.
pub fn refresh_portal_settings() {
    let now = now_ms();
    let prev = LAST_REFRESH_MS.load(Ordering::Relaxed);
    if prev != 0 && now.saturating_sub(prev) < REFRESH_COOLDOWN_MS {
        return;
    }
    if REFRESHING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    LAST_REFRESH_MS.store(now, Ordering::Relaxed);
    crate::spawn_thread("arke-portal-settings", || {
        query_portal_settings_blocking();
        REFRESHING.store(false, Ordering::Release);
    });
}

fn query_portal_settings_blocking() {
    let res: Result<(Option<u32>, Option<bool>), ashpd::Error> =
        futures_lite::future::block_on(async {
            let proxy = ashpd::desktop::settings::Settings::new().await?;
            let accent = proxy.accent_color().await.ok().map(|c| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "values are clamped to [0.0, 1.0] before multiplying by 255.0"
                )]
                let chan = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
                let r = chan(c.red());
                let g = chan(c.green());
                let b = chan(c.blue());
                (r << 16) | (g << 8) | b
            });
            let reduced = proxy
                .reduced_motion()
                .await
                .ok()
                .map(|m| m == ashpd::desktop::settings::ReducedMotion::ReducedMotion);
            Ok((accent, reduced))
        });

    if let Ok((accent, reduced)) = res {
        if let Some(rgb) = accent {
            ACCENT_PACKED.store(0x0100_0000 | (rgb & 0x00FF_FFFF), Ordering::Relaxed);
        }
        if let Some(red) = reduced {
            REDUCED_MOTION.store(red, Ordering::Relaxed);
        }
    }
}

/// Whether animations are enabled (inverse of XDG Portal `reduced-motion`).
#[must_use]
pub fn animations_enabled() -> bool {
    !REDUCED_MOTION.load(Ordering::Relaxed)
}

/// Desktop accent color as `0x00RRGGBB`, if reported by the portal.
#[must_use]
pub fn system_accent() -> Option<u32> {
    let packed = ACCENT_PACKED.load(Ordering::Relaxed);
    if packed & 0x0100_0000 != 0 {
        Some(packed & 0x00FF_FFFF)
    } else {
        None
    }
}

/// Whether the active network connection is metered (XDG Desktop Portal `NetworkMonitor`).
#[must_use]
pub fn connection_metered() -> bool {
    futures_lite::future::block_on(async {
        let proxy = ashpd::desktop::network_monitor::NetworkMonitor::new()
            .await
            .ok()?;
        proxy.is_metered().await.ok()
    })
    .unwrap_or(false)
}

/// Whether heavy background work (index rebuilds) should run now: defers on low battery (<15%
/// discharging).
#[must_use]
pub fn background_work_ok() -> bool {
    let Ok(rd) = fs::read_dir("/sys/class/power_supply") else {
        return true;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        let kind = fs::read_to_string(dir.join("type")).unwrap_or_default();
        if kind.trim() != "Battery" {
            continue;
        }
        let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
        if status.trim() == "Discharging"
            && let Ok(cap) = fs::read_to_string(dir.join("capacity"))
            && let Ok(pct) = cap.trim().parse::<u32>()
            && pct < 15
        {
            return false;
        }
    }
    true
}
