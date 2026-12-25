//! Bounded Pango layout cache for terminal glyph runs.
//!
//! Cached layouts are copies of the renderer's configured prototype layout, so
//! the prototype is never mutated. Callers must treat returned layouts as
//! read-only, and IME preedit text must bypass this cache.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use pangocairo::pango;

/// Set-associative cache geometry: 128 sets of 2 ways (256 entries).
const SETS: usize = 128;
const WAYS: usize = 2;
/// Longest text (UTF-8 bytes) cached verbatim; longer rows reuse the scratch
/// layout instead of allocating a new layout for every unique line.
const MAX_TEXT_BYTES: usize = 64;

struct Slot {
    // Dropped before `layout`: the line handle only bumps the line refcount and
    // must never keep the owning layout alive.
    line: Option<pango::LayoutLine>,
    variant: usize,
    text: Box<str>,
    layout: pango::Layout,
    width: i32,
    height: i32,
    baseline: f64,
    stamp: u64,
}

fn single_line(layout: &pango::Layout, text: &str) -> Option<pango::LayoutLine> {
    let line_break = text.chars().any(|ch| {
        matches!(
            ch,
            '\n' | '\r' | '\u{000b}' | '\u{000c}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        )
    });
    if line_break || layout.line_count() != 1 {
        return None;
    }
    layout.line_readonly(0)
}

struct Set {
    slots: Vec<Slot>,
}

/// A fixed-capacity, two-way set-associative cache of shaped layouts keyed by
/// font variant and exact text.
pub(super) struct Layouts {
    sets: [Set; SETS],
    clock: u64,
    scratch: Option<pango::Layout>,
}

impl Default for Layouts {
    fn default() -> Self {
        Self {
            sets: std::array::from_fn(|_| Set { slots: Vec::new() }),
            clock: 0,
            scratch: None,
        }
    }
}

impl Layouts {
    /// Return a cached layout for `text` in `variant`, its pixel width, and its
    /// baseline in physical pixels.
    ///
    /// `prototype` is copied on misses and never modified. Texts longer than
    /// [`MAX_TEXT_BYTES`] go through one reusable scratch layout and are not
    /// cached. Cache hits check the exact text and variant after hashing.
    #[cfg(test)]
    pub(super) fn get(
        &mut self,
        prototype: &pango::Layout,
        fonts: &[pango::FontDescription; 4],
        variant: usize,
        text: &str,
    ) -> (pango::Layout, i32, f64) {
        let (layout, _, width, _, baseline) = self.get_line(prototype, fonts, variant, text);
        (layout.clone(), width, baseline)
    }

    /// Return a cached layout and, when suitable, its single-line handle.
    ///
    /// Long scratch layouts are mutated in place on every call, so their line
    /// handles are never cached and they fall back to full layout drawing.
    /// Returned references borrow from the cache; no layout or line handles
    /// are cloned on a hit.
    pub(super) fn get_line<'a>(
        &'a mut self,
        prototype: &pango::Layout,
        fonts: &[pango::FontDescription; 4],
        variant: usize,
        text: &str,
    ) -> (
        &'a pango::Layout,
        Option<&'a pango::LayoutLine>,
        i32,
        i32,
        f64,
    ) {
        let variant = variant.min(fonts.len() - 1);

        if text.len() > MAX_TEXT_BYTES {
            let scratch = self.scratch.get_or_insert_with(|| prototype.copy());
            scratch.set_font_description(Some(&fonts[variant]));
            scratch.set_text(text);
            let (width, height) = scratch.pixel_size();
            let baseline = f64::from(scratch.baseline()) / f64::from(pango::SCALE);
            return (&*scratch, None, width, height, baseline);
        }

        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        let set = &mut self.sets[slot_index(variant, text)];
        if let Some(index) = set
            .slots
            .iter()
            .position(|slot| slot.variant == variant && slot.text.as_ref() == text)
        {
            set.slots[index].stamp = stamp;
            let slot = &set.slots[index];
            return (
                &slot.layout,
                slot.line.as_ref(),
                slot.width,
                slot.height,
                slot.baseline,
            );
        }

        let layout = prototype.copy();
        layout.set_font_description(Some(&fonts[variant]));
        layout.set_text(text);
        let (width, height) = layout.pixel_size();
        let baseline = f64::from(layout.baseline()) / f64::from(pango::SCALE);
        let line = single_line(&layout, text);
        let slot = Slot {
            line,
            variant,
            text: Box::from(text),
            layout,
            width,
            height,
            baseline,
            stamp,
        };
        let index = if set.slots.len() < WAYS {
            if set.slots.is_empty() {
                set.slots.reserve(WAYS);
            }
            let index = set.slots.len();
            set.slots.push(slot);
            index
        } else {
            // Two-way LRU: replace the slot with the older timestamp.
            let victim = if set.slots[1].stamp < set.slots[0].stamp {
                1
            } else {
                0
            };
            set.slots[victim] = slot;
            victim
        };
        let slot = &set.slots[index];
        (
            &slot.layout,
            slot.line.as_ref(),
            slot.width,
            slot.height,
            slot.baseline,
        )
    }
}

fn hash_key(variant: usize, text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    variant.hash(&mut hasher);
    text.as_bytes().hash(&mut hasher);
    hasher.finish()
}

fn slot_index(variant: usize, text: &str) -> usize {
    (hash_key(variant, text) as usize) % SETS
}

#[cfg(test)]
mod tests {
    use super::*;
    use pangocairo::pango::prelude::FontMapExt;

    fn configured_prototype(scale: f64) -> pango::Layout {
        let font_map = pangocairo::FontMap::default();
        let context = font_map.create_context();
        pangocairo::functions::context_set_resolution(&context, 96.0 * scale);
        let layout = pango::Layout::new(&context);
        layout.set_single_paragraph_mode(true);
        layout.set_auto_dir(false);
        let attrs = pango::AttrList::new();
        attrs.insert(pango::AttrFontFeatures::new("liga=0,clig=0,calt=0,kern=0"));
        layout.set_attributes(Some(&attrs));
        layout
    }

    fn test_fonts() -> [pango::FontDescription; 4] {
        let base = pango::FontDescription::from_string("Monospace 12");
        std::array::from_fn(|variant| {
            let mut desc = base.clone();
            if variant & 1 != 0 {
                desc.set_weight(pango::Weight::Bold);
            }
            if variant & 2 != 0 {
                desc.set_style(pango::Style::Italic);
            }
            desc
        })
    }

    fn direct_metrics(scale: f64, font: &pango::FontDescription, text: &str) -> (i32, f64) {
        let layout = configured_prototype(scale);
        layout.set_font_description(Some(font));
        layout.set_text(text);
        let (width, _) = layout.pixel_size();
        let baseline = f64::from(layout.baseline()) / f64::from(pango::SCALE);
        (width, baseline)
    }

    fn total_slots(cache: &Layouts) -> usize {
        cache.sets.iter().map(|set| set.slots.len()).sum()
    }

    fn colliding_texts(variant: usize, count: usize) -> Vec<String> {
        let mut texts = Vec::with_capacity(count);
        let mut target = None;
        for i in 0..100_000u32 {
            let text = format!("v{i}");
            let index = slot_index(variant, &text);
            let target = *target.get_or_insert(index);
            if target == index {
                texts.push(text);
                if texts.len() == count {
                    return texts;
                }
            }
        }
        panic!("failed to find colliding texts");
    }

    #[test]
    fn cached_metrics_match_direct_layout_for_texts_and_styles() {
        for scale in [1.0, 1.5] {
            let prototype = configured_prototype(scale);
            let fonts = test_fonts();
            let mut cache = Layouts::default();
            for variant in 0..fonts.len() {
                for text in ["A", "中", "😀", "AB", "e\u{301}", "中A"] {
                    let (layout, width, baseline) = cache.get(&prototype, &fonts, variant, text);
                    let (expected_width, expected_baseline) =
                        direct_metrics(scale, &fonts[variant], text);
                    assert_eq!(width, expected_width, "{variant} {text:?} width");
                    assert_eq!(baseline, expected_baseline, "{variant} {text:?} baseline");
                    assert_eq!(layout.pixel_size().0, width);
                    assert_eq!(
                        f64::from(layout.baseline()) / f64::from(pango::SCALE),
                        baseline
                    );
                    assert_eq!(layout.text().as_str(), text);
                    assert_eq!(
                        layout.font_description().expect("layout font").to_string(),
                        fonts[variant].to_string()
                    );
                }
            }
        }
    }

    #[test]
    fn single_line_handles_are_cached_and_line_breaks_fall_back() {
        let prototype = configured_prototype(1.0);
        let fonts = test_fonts();
        let mut cache = Layouts::default();
        let (width, baseline) = {
            let (layout, line, width, _, baseline) = cache.get_line(&prototype, &fonts, 0, "中");
            let line = line.expect("single-line handle");
            assert_eq!(layout.line_count(), 1);
            assert!(!line.runs().is_empty());
            (width, baseline)
        };
        let set = slot_index(0, "中");
        assert!(cache.sets[set].slots.iter().any(|slot| {
            slot.variant == 0 && slot.text.as_ref() == "中" && slot.line.is_some()
        }));

        {
            let (_, hit_line, hit_width, _, hit_baseline) =
                cache.get_line(&prototype, &fonts, 0, "中");
            assert!(hit_line.is_some());
            assert_eq!((hit_width, hit_baseline), (width, baseline));
        }

        {
            let (_, broken_line, _, _, _) = cache.get_line(&prototype, &fonts, 0, "a\nb");
            assert!(broken_line.is_none());
        }
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        {
            let (_, long_line, _, _, _) = cache.get_line(&prototype, &fonts, 0, long.as_str());
            assert!(long_line.is_none());
        }

        let (cached, cached_width, cached_baseline) = cache.get(&prototype, &fonts, 0, "中");
        assert_eq!(cached.text().as_str(), "中");
        assert_eq!((cached_width, cached_baseline), (width, baseline));
    }

    #[test]
    fn repeated_glyph_hits_keep_text_metrics_and_variant() {
        let prototype = configured_prototype(1.25);
        let fonts = test_fonts();
        let mut cache = Layouts::default();
        for (variant, text) in [(0, "中"), (1, "😀"), (2, "A"), (3, "ab")] {
            let (first, width, baseline) = cache.get(&prototype, &fonts, variant, text);
            let set = slot_index(variant, text);
            let slots_before = cache.sets[set].slots.len();
            let stamp_before = cache.sets[set]
                .slots
                .iter()
                .find(|slot| slot.variant == variant && slot.text.as_ref() == text)
                .expect("inserted slot")
                .stamp;
            for _ in 0..3 {
                let (hit, hit_width, hit_baseline) = cache.get(&prototype, &fonts, variant, text);
                assert_eq!(hit.text().as_str(), text);
                assert_eq!((hit_width, hit_baseline), (width, baseline));
                assert_eq!(
                    hit.font_description().expect("layout font").to_string(),
                    fonts[variant].to_string()
                );
            }
            assert_eq!(cache.sets[set].slots.len(), slots_before);
            let stamp_after = cache.sets[set]
                .slots
                .iter()
                .find(|slot| slot.variant == variant && slot.text.as_ref() == text)
                .expect("hit slot")
                .stamp;
            assert!(stamp_after > stamp_before);
            assert_eq!(first.text().as_str(), text);
        }

        let (a0, w0, b0) = cache.get(&prototype, &fonts, 0, "A");
        let (b0_layout, wb, bb) = cache.get(&prototype, &fonts, 0, "B");
        let (a1, w1, b1) = cache.get(&prototype, &fonts, 1, "A");
        assert_eq!(a0.text().as_str(), "A");
        assert_eq!(b0_layout.text().as_str(), "B");
        assert_eq!(a1.text().as_str(), "A");
        assert_eq!(
            a1.font_description().expect("layout font").to_string(),
            fonts[1].to_string()
        );
        assert_eq!((w0, b0), direct_metrics(1.25, &fonts[0], "A"));
        assert_eq!((wb, bb), direct_metrics(1.25, &fonts[0], "B"));
        assert_eq!((w1, b1), direct_metrics(1.25, &fonts[1], "A"));
    }

    #[test]
    fn colliding_keys_use_two_ways_and_evict_lru() {
        let prototype = configured_prototype(1.0);
        let fonts = test_fonts();
        let mut cache = Layouts::default();
        let texts = colliding_texts(0, 3);
        let set = slot_index(0, &texts[0]);
        assert_eq!(slot_index(0, &texts[1]), set);
        assert_eq!(slot_index(0, &texts[2]), set);

        let (a, _, _) = cache.get(&prototype, &fonts, 0, texts[0].as_str());
        let (b, _, _) = cache.get(&prototype, &fonts, 0, texts[1].as_str());
        assert_eq!(cache.sets[set].slots.len(), WAYS);
        assert_eq!(a.text().as_str(), texts[0].as_str());
        assert_eq!(b.text().as_str(), texts[1].as_str());

        // Touch the older slot so the second entry becomes the LRU victim.
        let (a_hit, _, _) = cache.get(&prototype, &fonts, 0, texts[0].as_str());
        assert_eq!(a_hit.text().as_str(), texts[0].as_str());
        let (c, _, _) = cache.get(&prototype, &fonts, 0, texts[2].as_str());
        assert_eq!(c.text().as_str(), texts[2].as_str());
        assert_eq!(cache.sets[set].slots.len(), WAYS);
        let cached: Vec<&str> = cache.sets[set]
            .slots
            .iter()
            .map(|slot| slot.text.as_ref())
            .collect();
        assert!(cached.contains(&texts[0].as_str()));
        assert!(cached.contains(&texts[2].as_str()));
        assert!(!cached.contains(&texts[1].as_str()));

        // Handles already returned remain valid independent objects.
        assert_eq!(a.text().as_str(), texts[0].as_str());
        assert_eq!(b.text().as_str(), texts[1].as_str());
        assert_eq!(c.text().as_str(), texts[2].as_str());
    }

    #[test]
    fn cache_never_exceeds_fixed_slot_capacity() {
        let prototype = configured_prototype(1.0);
        let fonts = test_fonts();
        let mut cache = Layouts::default();
        let count = SETS * WAYS + 44;
        for i in 0..count {
            let text = format!("k{i}");
            let _ = cache.get(&prototype, &fonts, i % 4, text.as_str());
        }
        let total = total_slots(&cache);
        assert!(cache.sets.iter().all(|set| set.slots.len() <= WAYS));
        assert!(total <= SETS * WAYS);
        assert!(total < count);

        let last = count - 1;
        let text = format!("k{last}");
        let variant = last % 4;
        let (layout, width, baseline) = cache.get(&prototype, &fonts, variant, text.as_str());
        assert_eq!(layout.text().as_str(), text);
        assert_eq!(
            (width, baseline),
            direct_metrics(1.0, &fonts[variant], text.as_str())
        );
        assert!(cache.sets.iter().all(|set| set.slots.len() <= WAYS));
    }

    #[test]
    fn long_text_uses_reusable_scratch_without_caching() {
        let prototype = configured_prototype(1.0);
        let fonts = test_fonts();
        let mut cache = Layouts::default();
        assert_eq!(total_slots(&cache), 0);

        let first = "x".repeat(MAX_TEXT_BYTES + 1);
        let (first_layout, width, baseline) = cache.get(&prototype, &fonts, 0, first.as_str());
        assert_eq!(first_layout.text().as_str(), first.as_str());
        assert_eq!(
            (width, baseline),
            direct_metrics(1.0, &fonts[0], first.as_str())
        );
        assert_eq!(total_slots(&cache), 0);
        assert!(cache.scratch.is_some());

        let second = "日志行".repeat(20);
        assert!(second.len() > MAX_TEXT_BYTES);
        let (second_layout, width, baseline) = cache.get(&prototype, &fonts, 0, second.as_str());
        assert_eq!(second_layout.text().as_str(), second.as_str());
        assert_eq!(
            (width, baseline),
            direct_metrics(1.0, &fonts[0], second.as_str())
        );
        assert_eq!(total_slots(&cache), 0);
        // The scratch layout is reused in place, so both handles alias it.
        assert_eq!(first_layout.text().as_str(), second.as_str());
        assert_eq!(second_layout.text().as_str(), second.as_str());

        let boundary = "y".repeat(MAX_TEXT_BYTES);
        let (layout, _, _) = cache.get(&prototype, &fonts, 0, boundary.as_str());
        assert_eq!(layout.text().as_str(), boundary.as_str());
        assert_eq!(total_slots(&cache), 1);
    }

    #[test]
    fn get_never_mutates_prototype_layout() {
        let prototype = configured_prototype(1.0);
        let fonts = test_fonts();
        prototype.set_font_description(Some(&fonts[0]));
        prototype.set_text("PROTO");
        let before_text = prototype.text().to_string();
        let before_font = prototype
            .font_description()
            .expect("prototype font")
            .to_string();
        let before_width = prototype.pixel_size().0;
        let before_baseline = prototype.baseline();

        let mut cache = Layouts::default();
        let _ = cache.get(&prototype, &fonts, 1, "中");
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        let _ = cache.get(&prototype, &fonts, 2, long.as_str());

        assert_eq!(prototype.text().as_str(), before_text.as_str());
        assert_eq!(
            prototype
                .font_description()
                .expect("prototype font")
                .to_string(),
            before_font
        );
        assert_eq!(prototype.pixel_size().0, before_width);
        assert_eq!(prototype.baseline(), before_baseline);
    }
}
