//! Пиксельная космическая сцена главного окна.
//!
//! Рисуется в собственный маленький буфер (480 px по ширине), который затем
//! растягивается на всю центральную область текстурой с `NEAREST`. Так сцена
//! остаётся честно пиксельной, не завися от размера окна, и не пересобирается
//! каждый кадр.
//!
//! Композиция повторяет референс: тёмное звёздное небо, редкие крестовые
//! блики, большая луна справа (освещённая левая кромка, кратеры и неровный
//! рельеф) и тёмные волнистые гряды у нижнего края.

use eframe::egui;

type Rgb = (u8, u8, u8);

/// Ширина внутреннего буфера сцены в пикселях арта.
pub(super) const SCENE_WIDTH: u32 = 480;

struct Canvas {
    w: i32,
    h: i32,
    px: Vec<egui::Color32>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w: w as i32,
            h: h as i32,
            px: vec![egui::Color32::from_rgb(8, 9, 29); (w * h) as usize],
        }
    }

    fn new_transparent(w: u32, h: u32) -> Self {
        Self {
            w: w as i32,
            h: h as i32,
            px: vec![egui::Color32::TRANSPARENT; (w * h) as usize],
        }
    }

    fn put(&mut self, x: i32, y: i32, color: Rgb) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        self.px[(y * self.w + x) as usize] = egui::Color32::from_rgb(color.0, color.1, color.2);
    }
}

/// Собирает изображение сцены заданной высоты (ширина фиксирована).
pub(super) fn render_space_scene(height: u32) -> egui::ColorImage {
    let width = SCENE_WIDTH;
    let height = height.max(120);
    let mut canvas = Canvas::new(width, height);

    paint_background(&mut canvas);
    paint_stars(&mut canvas);
    paint_sparkles(&mut canvas);
    paint_horizon(&mut canvas);
    paint_planet(&mut canvas);

    egui::ColorImage::new([width as usize, height as usize], canvas.px)
}

/// Отдельный слой луны с прозрачным фоном. Рисуется поверх облаков, чтобы
/// они уходили за диск, но сама текстура создаётся один раз на размер.
pub(super) fn render_moon(height: u32) -> egui::ColorImage {
    let width = SCENE_WIDTH;
    let height = height.max(120);
    let mut canvas = Canvas::new_transparent(width, height);
    paint_planet(&mut canvas);
    egui::ColorImage::new([width as usize, height as usize], canvas.px)
}

fn paint_background(canvas: &mut Canvas) {
    let h = canvas.h.max(1) as f32;
    // Дискретные полосы вместо плавного градиента: 16-битный фон.
    const BANDS: [(f32, Rgb); 6] = [
        (0.00, (13, 14, 40)),
        (0.16, (12, 13, 37)),
        (0.34, (11, 12, 34)),
        (0.52, (10, 11, 31)),
        (0.70, (9, 10, 28)),
        (0.86, (7, 8, 23)),
    ];
    for y in 0..canvas.h {
        let t = y as f32 / h;
        let mut color = BANDS[0].1;
        for (threshold, band) in BANDS {
            if t >= threshold {
                color = band;
            }
        }
        for x in 0..canvas.w {
            canvas.put(x, y, color);
        }
    }
}

fn paint_stars(canvas: &mut Canvas) {
    // Редкая россыпь. Позиции и яркость детерминированы: сцена не мерцает
    // между кадрами и не превращается в визуальный шум. Каждая звезда —
    // квадрат из одного цвета, без полупрозрачности.
    for index in 0..150u32 {
        let hash = hash_noise(index as i32, 7, 0x51ED_270B);
        let x = (hash * canvas.w as f32) as i32;
        let y = (hash_noise(index as i32, 13, 0x9E37_79B9) * canvas.h as f32) as i32;

        let bright = hash_noise(index as i32, 29, 0x27D4_EB2F);
        let (color, size) = if bright > 0.93 {
            ((232, 226, 255), 2)
        } else if bright > 0.78 {
            ((165, 139, 255), 2)
        } else if bright > 0.46 {
            ((120, 112, 196), 1)
        } else {
            ((78, 76, 148), 1)
        };
        for oy in 0..size {
            for ox in 0..size {
                canvas.put(x + ox, y + oy, color);
            }
        }
    }
}

fn paint_sparkles(canvas: &mut Canvas) {
    // Несколько ярких звёзд с четырьмя лучами — как в референсе.
    // Каждый шаг луча — отдельный дискретный оттенок, без полупрозрачности.
    let sparkles = [
        (0.17_f32, 0.16_f32, 9.0_f32),
        (0.55, 0.10, 6.0),
        (0.62, 0.70, 3.5),
        (0.87, 0.22, 3.0),
        (0.33, 0.53, 2.5),
        (0.72, 0.43, 2.0),
    ];
    const ARM: [Rgb; 4] = [
        (74, 66, 150),
        (100, 90, 190),
        (132, 118, 224),
        (176, 158, 255),
    ];

    for (nx, ny, size) in sparkles {
        let cx = (nx * canvas.w as f32) as i32;
        let cy = (ny * canvas.h as f32) as i32;
        let arm = (size.round() as i32).max(1);

        for step in 1..=arm {
            let level = ((step as f32 / arm as f32) * (ARM.len() - 1) as f32) as usize;
            let color = ARM[level.min(ARM.len() - 1)];
            canvas.put(cx + step, cy, color);
            canvas.put(cx - step, cy, color);
            canvas.put(cx, cy + step, color);
            canvas.put(cx, cy - step, color);
        }
        // Диагональные короткие лучи — только тёмный уровень.
        for step in 1..=(arm / 2).max(1) {
            canvas.put(cx + step, cy + step, ARM[0]);
            canvas.put(cx - step, cy + step, ARM[0]);
            canvas.put(cx + step, cy - step, ARM[0]);
            canvas.put(cx - step, cy - step, ARM[0]);
        }
        // Ядро.
        canvas.put(cx, cy, (232, 226, 255));
        if arm > 3 {
            canvas.put(cx + 1, cy, (232, 226, 255));
            canvas.put(cx - 1, cy, (232, 226, 255));
            canvas.put(cx, cy + 1, (232, 226, 255));
            canvas.put(cx, cy - 1, (232, 226, 255));
        }
    }
}

/// Волнистые тёмные гряды у нижнего края. Рисуются до планеты, поэтому
/// луна остаётся на переднем плане.
fn paint_horizon(canvas: &mut Canvas) {
    let w = canvas.w as f32;
    let h = canvas.h as f32;

    struct Layer {
        baseline: f32,
        amplitude: f32,
        phase: f32,
        top: Rgb,
        bottom: Rgb,
    }

    let layers = [
        Layer {
            baseline: 0.775,
            amplitude: 0.045,
            phase: 0.4,
            top: (22, 19, 55),
            bottom: (13, 12, 36),
        },
        Layer {
            baseline: 0.845,
            amplitude: 0.038,
            phase: 2.1,
            top: (17, 15, 46),
            bottom: (9, 9, 27),
        },
        Layer {
            baseline: 0.925,
            amplitude: 0.028,
            phase: 4.3,
            top: (13, 12, 36),
            bottom: (6, 6, 20),
        },
    ];

    for layer in layers {
        for x in 0..canvas.w {
            let fx = x as f32 / w.max(1.0);
            let wave = (fx * 5.4 + layer.phase).sin() * 0.60
                + (fx * 11.0 + layer.phase * 1.7).sin() * 0.22
                + (fx * 2.1 + layer.phase * 0.6).cos() * 0.18;
            let y0 = ((layer.baseline + wave * layer.amplitude) * h).round() as i32;
            for y in y0..canvas.h {
                let t = (y - y0) as f32 / (h - y0 as f32).max(1.0);
                // Две дискретные полосы вместо плавного перехода.
                let color = if t < 0.55 { layer.top } else { layer.bottom };
                canvas.put(x, y, color);
            }
        }
    }
}

fn paint_planet(canvas: &mut Canvas) {
    let w = canvas.w as f32;
    let h = canvas.h as f32;

    let radius = h * 0.545;
    let cx = w * 1.015;
    let cy = h * 0.79;

    // Ступенчатый ореол: два дискретных кольца, без мягкого свечения.
    let glow = radius + 3.5;
    for y in (cy - glow).max(0.0) as i32..(cy + glow).min(h) as i32 {
        for x in (cx - glow).max(0.0) as i32..(cx + glow).min(w) as i32 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance > radius + 1.6 {
                if distance <= radius + 3.5 {
                    canvas.put(x, y, (24, 22, 60));
                }
            } else if distance > radius {
                canvas.put(x, y, (36, 32, 82));
            }
        }
    }

    const SURFACE: [Rgb; 7] = [
        (28, 20, 64),
        (41, 30, 92),
        (58, 43, 124),
        (79, 59, 158),
        (106, 82, 196),
        (139, 112, 226),
        (180, 156, 255),
    ];
    const DEEP: Rgb = (22, 16, 52);
    const MID_RIDGE: Rgb = (146, 124, 232);
    const LIT_RIM: Rgb = (196, 180, 255);

    let planet_radius_units = 34.0_f32;

    for y in (cy - radius).max(0.0) as i32..(cy + radius).min(h) as i32 {
        for x in (cx - radius).max(0.0) as i32..(cx + radius).min(w) as i32 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance > radius {
                continue;
            }

            // Приводим координаты к тем же единицам, что и у маленькой луны
            // в панели трея: рельеф и кратеры выглядят знакомо, но крупнее.
            let ux = dx / radius * planet_radius_units;
            let uy = dy / radius * planet_radius_units;
            let terrain = planet_height(ux, uy);
            let slope_x = planet_height(ux + 1.0, uy) - planet_height(ux - 1.0, uy);
            let slope_y = planet_height(ux, uy + 1.0) - planet_height(ux, uy - 1.0);

            let nx = dx / radius;
            let ny = dy / radius;
            // Свет падает сверху-слева.
            let directional = (-nx * 0.62 - ny * 0.74).clamp(-1.0, 1.0);
            let relief_light = -slope_x * 1.55 - slope_y * 1.15;
            let lighting = (directional + relief_light).clamp(-1.0, 1.0);

            let tonal = (0.20 + lighting.max(0.0) * 0.60 + (terrain - 0.5) * 0.70).clamp(0.0, 1.0);
            let palette_index =
                ((tonal * (SURFACE.len() - 1) as f32).round() as usize).min(SURFACE.len() - 1);
            let mut color = SURFACE[palette_index];

            let flow_x = ux + uy * 0.28;
            let flow_y = uy - ux * 0.20;
            let maria = value_noise(flow_x * 0.19 + 7.0, flow_y * 0.17 - 12.0, 0xA341_316C);
            if maria < 0.32 && lighting < 0.76 {
                color = mix(color, DEEP, (0.32 - maria) * 0.70);
            } else if maria > 0.71 && lighting > 0.08 {
                color = mix(color, MID_RIDGE, (maria - 0.71) * 0.52);
            }

            for (ox, oy, rx, ry, depth) in [
                (-24.0_f32, -20.0, 5.6_f32, 4.6_f32, 0.34_f32),
                (-15.0, -27.0, 4.2, 3.2, 0.28),
                (-30.0, -8.0, 3.8, 4.6, 0.26),
                (-20.0, 4.0, 4.2, 3.2, 0.24),
                (-8.0, -15.0, 4.8, 2.8, 0.24),
                (-3.0, 11.0, 5.0, 4.0, 0.22),
                (-27.0, 15.0, 3.6, 3.2, 0.22),
                (-14.0, 21.0, 5.2, 4.0, 0.20),
                (-33.0, 3.0, 2.8, 3.4, 0.20),
                (-6.0, -3.0, 3.2, 2.6, 0.18),
                (-22.0, -2.0, 3.0, 3.0, 0.18),
                (-11.0, 10.0, 2.6, 2.2, 0.16),
                (-18.0, -10.0, 2.2, 2.0, 0.14),
                (-2.0, 26.0, 3.4, 2.8, 0.16),
            ] {
                let qx = (ux - ox) / rx;
                let qy = (uy - oy) / ry;
                let radial = (qx * qx + qy * qy).sqrt();
                let warp =
                    (value_noise((ux - ox) * 0.52 + 17.0, (uy - oy) * 0.52 - 9.0, 0xC801_3EA4)
                        - 0.5)
                        * 0.20;
                let crater = radial + warp;
                if crater < 0.72 {
                    color = mix(color, DEEP, (0.72 - crater) * depth);
                } else if crater < 1.04 && ux + uy < 1.0 {
                    color = mix(color, MID_RIDGE, (1.04 - crater) * depth * 0.42);
                }
            }

            let flecks = value_noise(flow_x * 0.92 + 29.0, flow_y * 0.88 + 3.0, 0xAD90_7A2D);
            if flecks < 0.18 && lighting < 0.66 {
                color = mix(color, DEEP, (0.18 - flecks) * 1.7);
            } else if flecks > 0.84 && lighting > 0.14 {
                color = mix(color, (166, 148, 248), (flecks - 0.84) * 1.4);
            }

            // Светлая кромка на освещённой стороне.
            let limb = radius - distance;
            let limb_width = radius * 0.085;
            if lighting > -0.04 && limb < limb_width {
                let edge = ((limb_width - limb) / limb_width).clamp(0.0, 1.0);
                let lit = ((lighting + 0.04) / 0.85).clamp(0.0, 1.0);
                color = mix(color, LIT_RIM, edge * lit * 0.72);
            }

            // Правая/нижняя сторона уходит в тень — объём диска.
            let shadow = ((nx * 0.55 + ny * 0.45) - 0.10).max(0.0);
            if shadow > 0.0 {
                color = mix(color, (14, 10, 34), shadow * 0.58);
            }

            // Квантуем цвет в ограниченную палитру: переходы становятся
            // дискретными, как в 16-битной графике, без плавных градиентов.
            canvas.put(x, y, quantize(color));
        }
    }
}

/// Пиксельный прямоугольник со снапом обеих границ по физической сетке.
/// Используется для одиночных пикселей звёзд и хвостов.
fn pixel_cell(
    painter: &egui::Painter,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: egui::Color32,
    ppp: f32,
) {
    let snap = |v: f32| (v * ppp).round() / ppp;
    let pw = (w * ppp).round().max(1.0) / ppp;
    let ph = (h * ppp).round().max(1.0) / ppp;
    painter.rect_filled(
        egui::Rect::from_min_size(egui::pos2(snap(x), snap(y)), egui::vec2(pw, ph)),
        egui::CornerRadius::ZERO,
        color,
    );
}

/// Заливка непрерывного горизонтального отрезка маски. Обе границы
/// округляются к одной физической сетке, поэтому соседние отрезки стыкуются
/// без щелей и наложений — именно они раньше читались как полосы.
fn pixel_span(
    painter: &egui::Painter,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    color: egui::Color32,
    ppp: f32,
) {
    let snap = |v: f32| (v * ppp).round() / ppp;
    let left = snap(x0);
    let right = snap(x1).max(left + 1.0 / ppp);
    let top = snap(y0);
    let bottom = snap(y1).max(top + 1.0 / ppp);
    painter.rect_filled(
        egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom)),
        egui::CornerRadius::ZERO,
        color,
    );
}

#[derive(Clone, Copy)]
struct CloudPalette {
    outline: egui::Color32,
    highlight: egui::Color32,
    light: egui::Color32,
    body: egui::Color32,
    mid: egui::Color32,
    deep: egui::Color32,
}

fn cloud_color(byte: u8, palette: CloudPalette) -> Option<egui::Color32> {
    match byte {
        b'o' => Some(palette.outline),
        b'h' => Some(palette.highlight),
        b'l' => Some(palette.light),
        b'b' => Some(palette.body),
        b'm' => Some(palette.mid),
        b'd' => Some(palette.deep),
        _ => None,
    }
}

// Шесть принципиально разных силуэтов. Маски статические: облако не меняет
// форму во время движения, поэтому спрайт остаётся чётким.
// Шесть принципиально разных спрайтов: различаются не только верхним
// контуром, но и нижним, торцами, высотой, плотностью и характером ступеней.
// 1 — длинное: высокая левая часть, плавный спад и тонкий правый торец.
const CLOUD_1: &[&str] = &[
    ".....oooo.................................",
    "...oommmmoo...............................",
    "..ommbbbbmmoo....oooooo...................",
    ".ombbbbbbbbmmoo.ommmmmmoooo...............",
    "ombbbbbbbbbbbmmombbbbbbmmbboooo...........",
    "obbbbbbbbbbbbbbmbbbbbbbbbbbbbbboo.........",
    "obbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbboooo.....",
    "obbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbooo..",
    ".obbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbboo",
    "..oobbbbbbbbbbbbbbbbbbbbbbbbbddddooobbbboo",
    "....oobbbbbbbbbbbbbbbbbbbbdddoooo...obbo..",
    "......ooooooooooooooooooooooo.......oooo..",
];
// 2 — компактное: широкий купол, боковой выступ и вырезанный низ.
const CLOUD_2: &[&str] = &[
    "..........oooo.........",
    "........oommmboo.......",
    "......oommbbbbbboo.....",
    "....oommbbbbbbbbbbooo..",
    "...ommbbbbbbbbbbbbbbbo.",
    "..ombbbbbbbbbbbbbbbbbo.",
    ".ombbbbbbbbbbbbbbbbbbo.",
    "obbbbbbbbbbbbbbbbbbbbbo",
    ".obbbbbbbbboobdbbbbddo.",
    "..obbbbbbbo..oodddddo..",
    "...oooooooo....oooooo..",
];
// 3 — диагональное: слева высокий блок, справа два низких уступа.
const CLOUD_3: &[&str] = &[
    "..ooooo.........................",
    ".ommmmmo........................",
    "ombbbbbmo.....ooooo.............",
    "obbbbbbbmo...ommmmmo............",
    "obbbbbbbbmooombbbbbmooo.........",
    "obbbbbbbbbmmmbbbbbbbmmboooooo...",
    "obbbbbbbbbbbbbbbbbbbbbbbbbbbbo..",
    ".obbbbbbbbbbbbbbbbbbbbbbbbbbbboo",
    "..obbbbbbbbbbbbbbbbbbbbbbbbooo..",
    "...ooobbbbbbbbbbbbbbbbbdooo.....",
    "......oooooooooooooooooo........",
];
// 4 — широкое многогорбое: разные высоты, глубокая выемка и нижний выступ.
const CLOUD_4: &[&str] = &[
    ".....oooo......................oooo...........",
    "...oommmmoo..................oobbbboo.........",
    "..ommbbbbmmo....oooo........obbbbbbbbo........",
    ".ombbbbbbbbmo..ommmmo......obbbbbbbbbbo.......",
    "ombbbbbbbbbbmoombbbbmoooooobbbbbbbbbbbboooooo.",
    "obbbbbbbbbbbbmmbbbbbbmmbbbbbbbbbbbbbbbbbbbbbbo",
    "obbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbo",
    ".obbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbdddbbbbbbo.",
    "..obbbbbbbbbbbbbbbbbbbbbdbbbbbbbbddddddddddo..",
    "...oobbbbobbbbbbbbbbbbbooddddddddddoooooooo...",
    ".....oooo.obbbbbbbbbooo..oooooooooo...........",
    "..........oooooooooo..........................",
];
// 5 — высокое с «талией»: верхний купол, сужение посередине и нижний
// выступ. Единственный спрайт с вогнутым боковым контуром.
const CLOUD_5: &[&str] = &[
    ".....oooo.....",
    "...oommmboo...",
    "..omhbbbbmmo..",
    ".omhbbbbbbbmo.",
    ".obbbbbbbbbbo.",
    "..obbbbbbbbo..",
    "..obbbbbbbbo..",
    ".omhbbbbbbbbo.",
    ".obbbbbbbbbddo",
    "..obbbbbbbddo.",
    "...oobbbboo...",
    ".....oooo.....",
];
// 6 — разреженное: два отдельных верха, соединённых низкой массой.
const CLOUD_6: &[&str] = &[
    "...oooo............oooo........",
    "..ommmmo..........obbbbo.......",
    ".ombbbbmo........obbbbbbo......",
    "ombbbbbbmoooooooobbbbbbbboo....",
    "obbbbbbbbmmmmmmmbbbbbbbbbbbooo.",
    "obbbbbbbbbbbbbbbbbbddbbbbbbbbbo",
    ".obbbbboobbbbbbbbddoodbdbboooo.",
    "..obbbo..obbbbbbooo..odddo.....",
    "...ooo....oooooo......ooo......",
];

/// Дальние и ближние облака. Пятое поле — множитель размера пикселя,
/// чтобы спрайты отличались не только формой, но и масштабом.
type CloudSpec = (&'static [&'static str], f32, f32, f32, f32);

const FAR_CLOUDS: [CloudSpec; 3] = [
    (CLOUD_1, 0.05, 0.14, 11.0, 1.00),
    (CLOUD_3, 0.55, 0.30, 9.0, 1.00),
    (CLOUD_5, 0.30, 0.44, 14.0, 1.30),
];
const NEAR_CLOUDS: [CloudSpec; 3] = [
    (CLOUD_4, 0.65, 0.52, 17.0, 1.05),
    (CLOUD_2, 0.15, 0.22, 21.0, 1.15),
    (CLOUD_6, 0.80, 0.60, 18.0, 1.00),
];

/// Слой неба, который должен оказаться ПОЗАДИ луны: мерцающие звёзды и
/// облака. Луна рисуется отдельной текстурой после этого вызова.
pub(super) fn paint_sky_behind_moon(
    painter: &egui::Painter,
    rect: egui::Rect,
    time: f64,
    scale: f32,
) {
    if rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let ppp = painter.ctx().pixels_per_point();
    paint_twinkles(painter, rect, time as f32, scale, ppp);

    let far = CloudPalette {
        outline: egui::Color32::from_rgb(72, 63, 128),
        highlight: egui::Color32::from_rgb(104, 90, 178),
        light: egui::Color32::from_rgb(140, 122, 210),
        body: egui::Color32::from_rgb(31, 27, 68),
        mid: egui::Color32::from_rgb(45, 39, 92),
        deep: egui::Color32::from_rgb(17, 15, 41),
    };
    let near = CloudPalette {
        outline: egui::Color32::from_rgb(94, 81, 162),
        highlight: egui::Color32::from_rgb(146, 125, 222),
        light: egui::Color32::from_rgb(176, 158, 255),
        body: egui::Color32::from_rgb(43, 37, 92),
        mid: egui::Color32::from_rgb(62, 53, 122),
        deep: egui::Color32::from_rgb(21, 18, 50),
    };
    paint_cloud_layer(painter, rect, time, scale, ppp, &FAR_CLOUDS, far);
    paint_cloud_layer(painter, rect, time, scale, ppp, &NEAR_CLOUDS, near);
}

fn paint_cloud_layer(
    painter: &egui::Painter,
    rect: egui::Rect,
    time: f64,
    scale: f32,
    ppp: f32,
    specs: &[CloudSpec],
    palette: CloudPalette,
) {
    for (mask, base_x, base_y, speed, size_mul) in specs {
        // Пиксель спрайта — целое число физических пикселей. Тогда все
        // внутренние границы маски лежат на одной сетке и не «дышат» при
        // движении, а шаг облака всегда равен ровно одному экранному пикселю.
        let cell_px = (2.2 * scale * size_mul * ppp).round().max(1.0);
        let cell = cell_px / ppp;
        let width = mask.iter().map(|row| row.len()).max().unwrap_or(0) as f32 * cell;

        // Позиция считается от абсолютного времени, без накопления дельты.
        // Облако входит из-за левого края, полностью пересекает область и
        // выходит за правый край; только после этого циклически возвращается.
        let span = rect.width() + width;
        let travel = time * *speed as f64 * scale as f64;
        let wrapped = (travel + (*base_x as f64) * rect.width() as f64).rem_euclid(span as f64);
        let start_x = rect.left() + wrapped as f32 - width;
        let start_y = rect.top() + base_y * rect.height();

        // Начало спрайта фиксируется на физической пиксельной сетке: дробная
        // часть координаты не пересчитывает контур, а просто переходит в
        // следующий пиксель целиком.
        let start_x = (start_x * ppp).round() / ppp;
        let start_y = (start_y * ppp).round() / ppp;

        for (row, line) in mask.iter().enumerate() {
            let y0 = start_y + row as f32 * cell;
            let y1 = y0 + cell;
            let bytes = line.as_bytes();
            let mut col = 0;
            while col < bytes.len() {
                let ch = bytes[col];
                let mut end = col + 1;
                while end < bytes.len() && bytes[end] == ch {
                    end += 1;
                }
                if let Some(color) = cloud_color(ch, palette) {
                    pixel_span(
                        painter,
                        start_x + col as f32 * cell,
                        y0,
                        start_x + end as f32 * cell,
                        y1,
                        color,
                        ppp,
                    );
                }
                col = end;
            }
        }
    }
}

fn paint_twinkles(painter: &egui::Painter, rect: egui::Rect, time: f32, scale: f32, ppp: f32) {
    const LEVELS: [egui::Color32; 3] = [
        egui::Color32::from_rgb(78, 76, 148),
        egui::Color32::from_rgb(150, 132, 230),
        egui::Color32::from_rgb(232, 226, 255),
    ];
    let cell = (2.0 * scale).round().max(1.0);
    let tau = std::f32::consts::TAU;

    for index in 0..24u32 {
        let nx = 0.04 + hash_noise(index as i32, 3, 0x2F1B_9D43) * 0.92;
        let ny = 0.04 + hash_noise(index as i32, 11, 0x7C3A_51EF) * 0.56;
        let phase = hash_noise(index as i32, 19, 0x51AB_77D1) * tau;
        // Дискретные уровни яркости: звезда «переключается», а не гаснет плавно.
        let wave = (time * 1.8 + phase).sin() * 0.5 + 0.5;
        let level = if wave > 0.72 {
            2
        } else if wave > 0.34 {
            1
        } else {
            0
        };
        let x = rect.left() + nx * rect.width();
        let y = rect.top() + ny * rect.height();
        let color = LEVELS[level];

        pixel_cell(painter, x, y, cell, cell, color, ppp);
        if index % 5 == 0 {
            // Четырёхлучевая звезда: центральный пиксель плюс короткие лучи.
            let arm = cell * 2.0;
            pixel_cell(painter, x - arm, y, arm, cell, color, ppp);
            pixel_cell(painter, x + cell, y, arm, cell, color, ppp);
            pixel_cell(painter, x, y - arm, cell, arm, color, ppp);
            pixel_cell(painter, x, y + cell, cell, arm, color, ppp);
        }
    }
}

/// Падающие звёзды. Каждый экземпляр имеет собственный период и фазу;
/// координаты вычисляются от времени начала полёта, поэтому звезда не
/// перезапускается в середине экрана. Траектория начинается за кадром и
/// заканчивается за противоположным краем.
pub(super) fn paint_shooting_stars(
    painter: &egui::Painter,
    rect: egui::Rect,
    time: f64,
    scale: f32,
) {
    if rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let ppp = painter.ctx().pixels_per_point();
    const COMETS: [(f32, f32, f32, f32, f32, f32, f32); 2] = [
        // offset, period, flight, start_x, start_y, end_x, end_y
        (0.0, 6.8, 1.55, 1.06, -0.14, -0.14, 1.12),
        (3.2, 10.5, 1.30, 1.04, -0.06, -0.22, 1.04),
    ];

    for (offset, period, flight, start_x, start_y, end_x, end_y) in COMETS {
        let local = (time as f32 + offset).rem_euclid(period);
        if local > flight {
            continue;
        }
        let progress = (local / flight).clamp(0.0, 1.0);
        let head_x = rect.left() + (start_x + (end_x - start_x) * progress) * rect.width();
        let head_y = rect.top() + (start_y + (end_y - start_y) * progress) * rect.height();

        let dir_x = (end_x - start_x) * rect.width();
        let dir_y = (end_y - start_y) * rect.height();
        let length = (dir_x * dir_x + dir_y * dir_y).sqrt().max(1.0);
        let ux = dir_x / length;
        let uy = dir_y / length;

        let cell = (2.0 * scale).round().max(1.0);
        // Хвост: дискретные сегменты, яркость падает ступенями.
        const TRAIL: [(f32, f32, (u8, u8, u8)); 8] = [
            (0.7, 2.0, (232, 226, 255)),
            (1.7, 1.8, (206, 194, 255)),
            (2.9, 1.6, (176, 158, 255)),
            (4.2, 1.4, (140, 124, 220)),
            (5.5, 1.2, (104, 90, 184)),
            (6.9, 1.0, (80, 70, 150)),
            (8.3, 0.8, (58, 50, 112)),
            (9.7, 0.6, (38, 32, 78)),
        ];
        for (distance, size, (r, g, b)) in TRAIL {
            let d = distance * cell * 1.4;
            let x = head_x - ux * d;
            let y = head_y - uy * d;
            pixel_cell(
                painter,
                x,
                y,
                cell * size,
                cell * size,
                egui::Color32::from_rgb(r, g, b),
                ppp,
            );
        }
        pixel_cell(
            painter,
            head_x,
            head_y,
            cell * 2.0,
            cell * 2.0,
            egui::Color32::from_rgb(240, 236, 255),
            ppp,
        );
        pixel_cell(
            painter,
            head_x + cell * 0.5,
            head_y + cell * 0.5,
            cell,
            cell,
            egui::Color32::WHITE,
            ppp,
        );
    }
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let ch = |from: u8, to: u8| (from as f32 + (to as f32 - from as f32) * t).round() as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

/// Ограничивает цвет фиксированной палитрой луны: только дискретные оттенки,
/// без плавных градиентов.
fn quantize(color: Rgb) -> Rgb {
    const PALETTE: [Rgb; 11] = [
        (14, 10, 34),
        (20, 15, 46),
        (28, 20, 62),
        (38, 28, 84),
        (50, 38, 110),
        (64, 50, 138),
        (82, 64, 166),
        (104, 84, 194),
        (130, 108, 222),
        (162, 142, 246),
        (200, 184, 255),
    ];
    let mut best = PALETTE[0];
    let mut best_distance = u32::MAX;
    for candidate in PALETTE {
        let dr = color.0 as i32 - candidate.0 as i32;
        let dg = color.1 as i32 - candidate.1 as i32;
        let db = color.2 as i32 - candidate.2 as i32;
        let distance = (dr * dr + dg * dg + db * db) as u32;
        if distance < best_distance {
            best_distance = distance;
            best = candidate;
        }
    }
    best
}

fn planet_height(dx: f32, dy: f32) -> f32 {
    let flow_x = dx + dy * 0.28;
    let flow_y = dy - dx * 0.20;

    let warp_x = (value_noise(flow_x * 0.14 + 5.0, flow_y * 0.13 + 19.0, 0x6C8E_9CF5) - 0.5) * 5.0;
    let warp_y = (value_noise(flow_x * 0.13 - 17.0, flow_y * 0.15 + 8.0, 0xB529_7A4D) - 0.5) * 4.0;

    let u = flow_x + warp_x;
    let v = flow_y + warp_y;
    let broad = value_noise(u * 0.14 + 19.0, v * 0.13 - 7.0, 0x41C6_4E6D);
    let medium = value_noise(u * 0.33 - 5.0, v * 0.31 + 13.0, 0x2A91_7B3D);
    let fine = value_noise(u * 0.72 + 3.0, v * 0.69 - 11.0, 0x6D2B_79F5);
    let grain = value_noise(u * 1.18 - 23.0, v * 1.12 + 29.0, 0x9E37_79B9);

    let mut height = broad * 0.40 + medium * 0.32 + fine * 0.21 + grain * 0.07;

    for (ox, oy, rx, ry, depth) in [
        (-24.0_f32, -20.0, 5.6_f32, 4.6_f32, 0.12_f32),
        (-15.0, -27.0, 4.2, 3.2, 0.10),
        (-30.0, -8.0, 3.8, 4.6, 0.09),
        (-20.0, 4.0, 4.2, 3.2, 0.08),
        (-8.0, -15.0, 4.8, 2.8, 0.08),
    ] {
        let qx = (dx - ox) / rx;
        let qy = (dy - oy) / ry;
        let q = (qx * qx + qy * qy).sqrt();
        if q < 0.72 {
            height -= depth * (1.0 - q / 0.72);
        } else if q < 1.0 {
            height += depth * 0.24 * (1.0 - (q - 0.72) / 0.28);
        }
    }

    height
}

fn hash_noise(x: i32, y: i32, seed: u32) -> f32 {
    let mut value =
        (x as u32).wrapping_mul(0x8DA6_B343) ^ (y as u32).wrapping_mul(0xD816_3841) ^ seed;
    value ^= value >> 13;
    value = value.wrapping_mul(0x85EB_CA6B);
    value ^= value >> 16;
    (value & 0x00FF_FFFF) as f32 / 16_777_215.0
}

fn value_noise(x: f32, y: f32, seed: u32) -> f32 {
    let ix = x.floor() as i32;
    let iy = y.floor() as i32;
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let sx = fx * fx * (3.0 - 2.0 * fx);
    let sy = fy * fy * (3.0 - 2.0 * fy);

    let top_left = hash_noise(ix, iy, seed);
    let top_right = hash_noise(ix + 1, iy, seed);
    let bottom_left = hash_noise(ix, iy + 1, seed);
    let bottom_right = hash_noise(ix + 1, iy + 1, seed);

    let top = top_left + (top_right - top_left) * sx;
    let bottom = bottom_left + (bottom_right - bottom_left) * sx;
    top + (bottom - top) * sy
}
