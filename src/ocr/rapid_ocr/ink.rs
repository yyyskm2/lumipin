//! 检测框为模型识别保留的留白不属于字号和行距。只在底色稳定时收紧。
use super::{BgraImage, OcrLine, RectPx};

pub(super) fn trim_padding(image: &BgraImage, line: &mut OcrLine) {
    let r = line
        .rect_px
        .intersect(RectPx::new(0, 0, image.width as i32, image.height as i32));
    if r.height() < 12 || r.width() < 8 {
        return;
    }
    let pixel = |x: i32, y: i32| {
        let i = (y as usize * image.width as usize + x as usize) * 4;
        &image.pixels[i..i + 3]
    };
    let delta = |p: &[u8], q: &[u8]| {
        p.iter()
            .zip(q)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0)
    };
    let sample: Vec<_> = (r.left..r.right)
        .step_by((r.width() / 30).max(1) as usize)
        .flat_map(|x| [pixel(x, r.top), pixel(x, r.bottom - 1)])
        .collect();
    let Some(&bg) = sample
        .iter()
        .step_by(4)
        .find(|p| sample.iter().filter(|q| delta(p, q) < 18).count() * 4 >= sample.len() * 3)
    else {
        return;
    };
    let mut area = RectPx::new(r.right, r.bottom, r.left, r.top);
    for y in r.top..r.bottom {
        let (mut l, mut h, mut n) = (r.right, r.left, 0);
        for x in r.left..r.right {
            if delta(bg, pixel(x, y)) >= 48 {
                n += 1;
                l = l.min(x);
                h = x + 1;
            }
        }
        if n == 0 || n * 10 >= 9 * r.width() {
            continue;
        }
        area.left = area.left.min(l);
        area.right = area.right.max(h);
        area.top = area.top.min(y);
        area.bottom = y + 1;
    }
    if area.height() < 6 || area.height() * 3 < r.height() || area.width() * 2 < r.width() {
        return;
    }
    let tight =
        RectPx::new(area.left - 1, area.top - 1, area.right + 1, area.bottom + 1).intersect(r);
    line.rect_px = tight;
    for word in &mut line.words {
        let clipped = word.rect_px.intersect(tight);
        if !clipped.is_empty() {
            word.rect_px = clipped;
        }
    }
}

#[test]
fn ui_rows_keep_their_own_baselines() {
    let mut img = BgraImage::new_solid(300, 160, 20, 20, 20, 255);
    let mut rows = vec![];
    for y in [0, 54, 108] {
        for j in y + 12..y + 29 {
            for x in 16..216 {
                if x % 8 < 4 {
                    let i = (j * 300 + x) * 4;
                    img.pixels[i..i + 3].fill(240);
                }
            }
        }
        let mut line = OcrLine {
            rect_px: RectPx::new(8, y as i32, 224, y as i32 + 40),
            text: "Workspace options".into(),
            words: vec![],
        };
        trim_padding(&img, &mut line);
        assert_eq!(line.rect_px.height(), 19);
        rows.push(line);
    }
    assert_eq!(crate::ocr::cluster_lines_to_blocks(&rows).len(), 3);
}
