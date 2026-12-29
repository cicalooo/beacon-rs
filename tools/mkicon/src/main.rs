use std::fs::File;
use std::io::BufWriter;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: mkicon <out.png> [size]");
        std::process::exit(1);
    }
    let out = &args[1];
    let size: i32 = args
        .get(2)
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(256);

    if let Err(e) = write_icon(out, size) {
        eprintln!("mkicon: {e}");
        std::process::exit(1);
    }
}

fn write_icon(out: &str, size: i32) -> Result<(), String> {
    let s = size as usize;
    let mut pixels = vec![0u8; s * s * 4];
    let bg = [0x0fu8, 0x1b, 0x2e, 0xff]; // dark navy
    let cyan = [0x38u8, 0xbd, 0xf8, 0xff]; // accent
    let radius = size / 5;
    let cx = size / 2;
    let cy = size / 2;
    let outer = size * 32 / 100;
    let hole = size * 18 / 100;
    let dot = size * 6 / 100;

    for y in 0..size {
        for x in 0..size {
            let idx = (y as usize * s + x as usize) * 4;
            if !rounded_rect_contains(x, y, size, size, radius) {
                continue;
            }
            let d = (x - cx).abs() + (y - cy).abs();
            let px = if d < dot || (d >= hole && d < outer) {
                cyan
            } else {
                bg
            };
            pixels[idx..idx + 4].copy_from_slice(&px);
        }
    }

    let file = File::create(out).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(BufWriter::new(file), size as u32, size as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer
        .write_image_data(&pixels)
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn rounded_rect_contains(x: i32, y: i32, w: i32, h: i32, r: i32) -> bool {
    let rx = if x < r {
        r
    } else if x >= w - r {
        w - r - 1
    } else {
        x
    };
    let ry = if y < r {
        r
    } else if y >= h - r {
        h - r - 1
    } else {
        y
    };
    let dx = x - rx;
    let dy = y - ry;
    dx * dx + dy * dy <= r * r
}
