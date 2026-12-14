use serde::Deserialize;
use std::sync::OnceLock;

const CORPUS: &str = include_str!("../data/mac-corpus.json");
const RENDERER_PARAMETER: &str = "37446";
const WEBGL_FILE: &str = "webgl-chrome-158-llvmpipe.json";
const CHROME_HEIGHT: u32 = 60;

type Display = (u32, u32, u32, u32, u32, u32, u32);
type Window = (i64, i64, u32);
type Gpu = (String, u32, Vec<(u32, u32, u32)>, Vec<(usize, u32)>);
type Locale = (String, Vec<String>, u32);

#[derive(Deserialize)]
struct Corpus {
    displays: Vec<Display>,
    windows: Vec<Window>,
    gpus: Vec<Gpu>,
    locales: Vec<Locale>,
}

fn corpus() -> &'static Corpus {
    static PARSED: OnceLock<Corpus> = OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(CORPUS).expect("mac-corpus.json parses"))
}

#[derive(Clone, Debug)]
pub struct Identity {
    pub gpu: String,
    pub cores: u32,
    pub memory: u32,
    pub screen: (u32, u32),
    pub avail: (u32, u32),
    pub window: (u32, u32),
    pub device_pixel_ratio: u32,
    pub color_depth: u32,
    pub time_zone: String,
    pub languages: Vec<String>,
    pub swapped_gpu: bool,
}

pub fn recorded_gpu() -> Option<String> {
    let text = crate::machine::raw(WEBGL_FILE)?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let renderer = value["webgl"]["parameters"][RENDERER_PARAMETER].as_str()?;
    short_name(renderer)
}

pub fn recorded_pixel_ratio() -> Option<u32> {
    let text = crate::machine::raw("profile.json")?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value["window"]["devicePixelRatio"]
        .as_u64()
        .map(|ratio| ratio as u32)
}

pub fn active_gpu() -> Option<String> {
    match crate::session::current().identity.as_ref() {
        Some(identity) => Some(identity.gpu.clone()),
        None => recorded_gpu(),
    }
}

fn short_name(renderer: &str) -> Option<String> {
    let rest = renderer.split("Renderer: ").nth(1)?;
    Some(rest.split(',').next()?.trim().to_string())
}

fn renderer_string(gpu: &str) -> String {
    format!("ANGLE (Apple, ANGLE Metal Renderer: {gpu}, Unspecified Version)")
}

fn weighted<T>(items: &[T], weight: impl Fn(&T) -> u32, draw: f64) -> Option<&T> {
    let total: u64 = items.iter().map(|item| weight(item) as u64).sum();
    if total == 0 {
        return items.first();
    }
    let mut cursor = (draw * total as f64) as u64;
    for item in items {
        let value = weight(item) as u64;
        if cursor < value {
            return Some(item);
        }
        cursor -= value;
    }
    items.last()
}

fn draw(seed: u64, tag: &str) -> f64 {
    crate::drift::Sample::new(seed, 0.0).draw(tag)
}

pub fn active_renderer() -> Option<String> {
    crate::session::current()
        .identity
        .as_ref()
        .and_then(Identity::renderer)
}

pub fn synthesise(seed: u64, allow_gpu_swap: bool, zone: Option<&str>) -> Option<Identity> {
    let corpus = corpus();
    let recorded = recorded_gpu();
    let candidates: Vec<&Gpu> = match (&recorded, allow_gpu_swap) {
        (Some(name), false) => corpus.gpus.iter().filter(|(gpu, ..)| gpu == name).collect(),
        _ => corpus.gpus.iter().collect(),
    };
    let gpu = weighted(
        &candidates,
        |(_, total, ..)| *total,
        draw(seed, "identity.gpu"),
    )?;
    let (name, _, hardware, displays) = gpu;
    let (cores, memory, _) = *weighted(
        hardware,
        |(.., weight)| *weight,
        draw(seed, "identity.hardware"),
    )?;
    let recorded_ratio = (!allow_gpu_swap).then(recorded_pixel_ratio).flatten();
    let allowed: Vec<&(usize, u32)> = displays
        .iter()
        .filter(
            |(index, _)| match (recorded_ratio, corpus.displays.get(*index)) {
                (Some(ratio), Some(display)) => display.4 == ratio,
                _ => true,
            },
        )
        .collect();
    let display = weighted(
        &allowed,
        |(_, weight)| *weight,
        draw(seed, "identity.display"),
    )
    .and_then(|(index, _)| corpus.displays.get(*index))?;
    let (
        screen_width,
        screen_height,
        avail_width,
        avail_height,
        device_pixel_ratio,
        color_depth,
        _,
    ) = *display;
    let (inset_width, inset_height, _) = *weighted(
        &corpus.windows,
        |(.., weight)| *weight,
        draw(seed, "identity.window"),
    )?;
    let window_width =
        (avail_width as i64 - inset_width.max(0)).clamp(640, avail_width as i64) as u32;
    let window_height =
        (avail_height as i64 - inset_height.max(0)).clamp(480, avail_height as i64) as u32;
    let locales: Vec<&Locale> = match zone {
        Some(zone) => corpus
            .locales
            .iter()
            .filter(|(tz, ..)| tz == zone)
            .collect(),
        None => corpus.locales.iter().collect(),
    };
    let (time_zone, languages) = match weighted(
        &locales,
        |(.., weight)| *weight,
        draw(seed, "identity.locale"),
    ) {
        Some((zone, languages, _)) => (zone.clone(), languages.clone()),
        None => (
            zone.unwrap_or("UTC").to_string(),
            vec!["en-US".to_string(), "en".to_string()],
        ),
    };
    Some(Identity {
        gpu: name.clone(),
        cores,
        memory,
        screen: (screen_width, screen_height),
        avail: (avail_width, avail_height),
        window: (window_width, window_height),
        device_pixel_ratio,
        color_depth,
        time_zone,
        languages,
        swapped_gpu: recorded.as_deref() != Some(name.as_str()),
    })
}

impl Identity {
    pub fn window_metric(&self, key: &str) -> Option<f64> {
        let inner_height = self.window.1.saturating_sub(CHROME_HEIGHT).max(240);
        match key {
            "innerWidth" | "outerWidth" => Some(self.window.0 as f64),
            "outerHeight" => Some(self.window.1 as f64),
            "innerHeight" => Some(inner_height as f64),
            "devicePixelRatio" => Some(self.device_pixel_ratio as f64),
            _ => None,
        }
    }

    pub fn window_position(&self, key: &str) -> Option<f64> {
        match key {
            "screenX" => Some((self.avail.0.saturating_sub(self.window.0) / 2) as f64),
            "screenY" => Some(
                ((self.screen.1 - self.avail.1) + self.avail.1.saturating_sub(self.window.1) / 2)
                    as f64,
            ),
            _ => None,
        }
    }

    pub fn screen_metric(&self, key: &str) -> Option<f64> {
        match key {
            "width" => Some(self.screen.0 as f64),
            "height" => Some(self.screen.1 as f64),
            "availWidth" => Some(self.avail.0 as f64),
            "availHeight" => Some(self.avail.1 as f64),
            "colorDepth" => Some(self.color_depth as f64),
            _ => None,
        }
    }

    pub fn renderer(&self) -> Option<String> {
        self.swapped_gpu.then(|| renderer_string(&self.gpu))
    }
}

#[cfg(test)]
mod tests {
    use super::{recorded_gpu, recorded_pixel_ratio, synthesise};

    #[test]
    fn safe_identities_keep_the_recorded_gpu_and_ratio() {
        let gpu = recorded_gpu().expect("recorded gpu");
        let ratio = recorded_pixel_ratio().expect("recorded ratio");
        for seed in 0..200u64 {
            let identity = synthesise(seed, false, None).expect("identity");
            assert_eq!(identity.gpu, gpu);
            assert_eq!(identity.device_pixel_ratio, ratio);
            assert!(!identity.swapped_gpu);
        }
    }

    #[test]
    fn identities_stay_coherent() {
        for seed in 0..400u64 {
            for swap in [false, true] {
                let identity = synthesise(seed, swap, None).expect("identity");
                assert!(
                    identity.avail.0 <= identity.screen.0 && identity.avail.1 <= identity.screen.1
                );
                assert!(
                    identity.window.0 <= identity.avail.0 && identity.window.1 <= identity.avail.1
                );
                assert!(identity.cores >= 4 && identity.cores <= 32);
                assert!(identity.memory >= 4 && identity.memory <= 64);
                assert!([24, 30, 32].contains(&identity.color_depth));
                assert!(!identity.languages.is_empty() && !identity.time_zone.is_empty());
                assert!(
                    identity.window_metric("innerHeight").unwrap()
                        < identity.window_metric("outerHeight").unwrap()
                );
                assert_eq!(
                    identity.screen_metric("width"),
                    Some(identity.screen.0 as f64)
                );
                assert_eq!(identity.renderer().is_some(), identity.swapped_gpu);
            }
        }
    }

    #[test]
    fn unsafe_identities_span_gpu_classes() {
        let names: std::collections::HashSet<String> = (0..200u64)
            .map(|seed| synthesise(seed, true, None).expect("identity").gpu)
            .collect();
        assert!(names.len() >= 5, "{names:?}");
    }

    #[test]
    fn country_pins_the_time_zone() {
        for seed in 0..50u64 {
            let identity = synthesise(seed, false, Some("Europe/Tallinn")).expect("identity");
            assert_eq!(identity.time_zone, "Europe/Tallinn");
        }
    }
}
