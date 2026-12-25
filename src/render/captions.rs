//! Encode a sequence of dialogue cards as timed images. Only changed cards
//! need new pixels. The graph size scales with simultaneous layers, not lines.
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use crate::{cover::{self, RenderedCaption}, project::{Caption, Revision}, time::Rate};

pub(super) struct Layer {
    pub path: PathBuf,
    pub x: u32,
    pub y: u32,
    pub start_frame: i64,
    pub end_frame: i64,
    pub sequence: bool,
}

#[derive(Default)]
struct Cache {
    cards: HashMap<String, Arc<RenderedCaption>>,
    bytes: usize,
}

fn raster(cap: &Caption, w: u32, h: u32, strip: bool) -> anyhow::Result<Arc<RenderedCaption>> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    const LIMIT: usize = 16 * 1024 * 1024;
    let cache = CACHE.get_or_init(Default::default);
    // Timing, provenance and UUID do not affect pixels.
    let key = serde_json::to_string(&(w, h, strip, &cap.text, cap.style, cap.position, cap.color, cap.size, &cap.highlight))?;
    if let Some(card) = cache.lock().unwrap().cards.get(&key) {
        return Ok(card.clone());
    }
    let card = Arc::new(cover::render_card(cap, w, h, strip)?);
    let bytes = key.len() + card.png.len();
    if bytes <= LIMIT {
        let mut cache = cache.lock().unwrap();
        if cache.bytes + bytes > LIMIT {
            *cache = Cache::default();
        }
        if cache.cards.insert(key, card.clone()).is_none() {
            cache.bytes += bytes;
        }
    }
    Ok(card)
}

struct Event {
    start: i64,
    end: i64,
    file: String,
}

fn manifest(events: &[Event], blank: &str, rate: Rate) -> String {
    let mut out = String::from("ffconcat version 1.0\n");
    let micros = |f: i64| (f * 1_000_000 * i64::from(rate.den) + i64::from(rate.num) / 2) / i64::from(rate.num);
    let mut push = |name: &str, from: i64, to: i64| {
        // Subtract absolute timestamps to prevent cumulative drift at NTSC rates.
        let duration = micros(to) - micros(from);
        let _ = writeln!(out, "file {name}\noption framerate {}/{}\nduration {duration}us", rate.num, rate.den);
    };
    let mut end = 0;
    for event in events {
        if event.start > end {
            push(blank, end, event.start);
        }
        push(&event.file, event.start, event.end);
        end = event.end;
    }
    out
}

pub(super) async fn prepare(rev: &Revision, dir: &Path) -> anyhow::Result<Vec<Layer>> {
    if rev.captions.is_empty() { return Ok(vec![]); }
    let (cards, w, h, rate, dir) = (rev.captions.clone(), rev.width, rev.height, rev.rate, dir.to_owned());
    let cancel = tokio_util::sync::CancellationToken::new();
    let worker = cancel.clone();
    let _guard = cancel.drop_guard();
    tokio::task::spawn_blocking(move || {
        let mut layers = vec![];
        let mut streams: BTreeMap<(usize, u32, u32), Vec<Event>> = BTreeMap::new();
        let strip = cards.len() >= 12;
        let mut ends = Vec::<i64>::new();
        for (i, cap) in cards.iter().enumerate() {
            anyhow::ensure!(!worker.is_cancelled(), "已停止生成字幕");
            let img = raster(cap, w, h, strip)?;
            let file = format!("card-{i}.png");
            let path = dir.join(&file);
            fs::write(&path, &img.png)?;
            if !strip {
                layers.push(Layer { path, x: img.x, y: img.y, start_frame: cap.start_frame,
                    end_frame: cap.end_frame, sequence: false });
                continue;
            }
            // Preserve draw order even for overlapping titles and dialogue.
            let z = ends.iter().rposition(|&end| end > cap.start_frame).map_or(0, |i| i + 1);
            ends.truncate(z);
            ends.push(cap.end_frame);
            streams.entry((z, img.y, img.height)).or_default().push(Event {
                start: cap.start_frame, end: cap.end_frame, file,
            });
        }
        for (i, ((_, y, height), events)) in streams.into_iter().enumerate() {
            let blank = format!("clear-{height}.png");
            if !dir.join(&blank).is_file() {
                fs::write(dir.join(&blank), cover::encode_strip(&image::RgbaImage::new(w, height))?)?;
            }
            let path = dir.join(format!("strip-{i}.ffconcat"));
            fs::write(&path, manifest(&events, &blank, rate))?;
            layers.push(Layer { path, x: 0, y, start_frame: events[0].start,
                end_frame: events.last().unwrap().end, sequence: true });
        }
        Ok(layers)
    }).await?
}
