//! Rendering of key images in the backend.
//!
//! Key images used to be composed on an HTML canvas in the frontend and then sent back to the backend to be written to
//! devices. That meant devices only updated while the main webview existed. This module ports that renderer (see the
//! previous `renderImage` in `src/lib/rendererHelper.ts`) to Rust, so that devices keep updating with no webview at all.
//!
//! Callers do not render directly: they request a render of a slot with [`request_render`] or of a whole device with
//! [`request_device_render`]. A single worker task reads the current state of each requested slot, renders it and writes
//! it to the device, so that renders for a slot are never reordered and bursts of updates are coalesced.

use crate::shared::{ActionContext, ActionInstance, ActionState, Context, DEVICES};

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use base64::Engine as _;
use dashmap::DashMap;
use resvg::tiny_skia::{self, FilterQuality, Pixmap, PixmapPaint, Transform};
use resvg::usvg::{self, fontdb};
use tokio::sync::Notify;

const ALERT_PNG: &[u8] = include_bytes!("../../static/alert.png");
const OK_PNG: &[u8] = include_bytes!("../../static/ok.png");

/// How long the OK and alert overlays are shown for, matching the previous frontend behaviour.
const OVERLAY_DURATION: Duration = Duration::from_millis(1500);

/// Images bundled with the application that can be referenced with the `opendeck/` prefix.
fn builtin_image(name: &str) -> Option<&'static [u8]> {
	Some(match name {
		"alert.png" => ALERT_PNG,
		"ok.png" => OK_PNG,
		"cube.png" => include_bytes!("../../static/cube.png"),
		"multi-action.png" => include_bytes!("../../static/multi-action.png"),
		"toggle-action.png" => include_bytes!("../../static/toggle-action.png"),
		_ => return None,
	})
}

/// Fonts bundled with the frontend, so that the fonts offered in the title editor render the same with no webview.
const BUNDLED_FONTS: &[&str] = &[
	"Anton-Regular.ttf",
	"ArchivoBlack-Regular.ttf",
	"ComicNeue-Bold.ttf",
	"ComicNeue-BoldItalic.ttf",
	"ComicNeue-Italic.ttf",
	"ComicNeue-Light.ttf",
	"ComicNeue-LightItalic.ttf",
	"ComicNeue-Regular.ttf",
	"CourierPrime-Bold.ttf",
	"CourierPrime-BoldItalic.ttf",
	"CourierPrime-Italic.ttf",
	"CourierPrime-Regular.ttf",
	"FiraSans-Black.ttf",
	"FiraSans-BlackItalic.ttf",
	"FiraSans-Bold.ttf",
	"FiraSans-BoldItalic.ttf",
	"FiraSans-ExtraBold.ttf",
	"FiraSans-ExtraBoldItalic.ttf",
	"FiraSans-ExtraLight.ttf",
	"FiraSans-ExtraLightItalic.ttf",
	"FiraSans-Italic.ttf",
	"FiraSans-Light.ttf",
	"FiraSans-LightItalic.ttf",
	"FiraSans-Medium.ttf",
	"FiraSans-MediumItalic.ttf",
	"FiraSans-Regular.ttf",
	"FiraSans-SemiBold.ttf",
	"FiraSans-SemiBoldItalic.ttf",
	"FiraSans-Thin.ttf",
	"FiraSans-ThinItalic.ttf",
	"LiberationSans-Bold.ttf",
	"LiberationSans-BoldItalic.ttf",
	"LiberationSans-Italic.ttf",
	"LiberationSans-Regular.ttf",
	"LiberationSerif-Bold.ttf",
	"LiberationSerif-BoldItalic.ttf",
	"LiberationSerif-Italic.ttf",
	"LiberationSerif-Regular.ttf",
	"OpenSans-Italic-VariableFont_wdth,wght.ttf",
	"OpenSans-VariableFont_wdth,wght.ttf",
	"Tinos-Bold.ttf",
	"Tinos-BoldItalic.ttf",
	"Tinos-Italic.ttf",
	"Tinos-Regular.ttf",
];

fn load_bundled_font(name: &str) -> Option<Vec<u8>> {
	// In release builds, the frontend's static files are embedded in the binary.
	if let Some(app) = crate::APP_HANDLE.get()
		&& let Some(asset) = app.asset_resolver().get(format!("fonts/{name}"))
	{
		return Some(asset.bytes);
	}
	// In development builds, the frontend is served by the development server instead, so read the source tree.
	std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../static/fonts").join(name)).ok()
}

/// Options used to parse SVG documents, including the font database used for titles and for text inside SVG images.
static USVG_OPTIONS: LazyLock<usvg::Options<'static>> = LazyLock::new(|| {
	let mut database = fontdb::Database::new();
	database.load_system_fonts();
	for name in BUNDLED_FONTS {
		if let Some(data) = load_bundled_font(name) {
			database.load_font_data(data);
		}
	}
	// Match the generic sans-serif family used by the webview on each platform.
	#[cfg(target_os = "macos")]
	database.set_sans_serif_family("Helvetica");
	#[cfg(windows)]
	database.set_sans_serif_family("Arial");
	#[cfg(not(any(target_os = "macos", windows)))]
	database.set_sans_serif_family("Liberation Sans");

	usvg::Options {
		fontdb: Arc::new(database),
		..Default::default()
	}
});

/// Everything needed to render a slot apart from the action state itself.
pub struct RenderOptions {
	pub width: u32,
	pub height: u32,
	pub rotation: u16,
	pub pressed: bool,
	pub show_ok: bool,
	pub show_alert: bool,
}

enum LoadedImage {
	Raster(image::RgbaImage),
	Svg(Box<usvg::Tree>),
}

fn decode_image(bytes: &[u8]) -> Result<LoadedImage, anyhow::Error> {
	let trimmed = bytes.trim_ascii_start();
	if trimmed.starts_with(b"<") || trimmed.starts_with(&[0x1f, 0x8b]) {
		return Ok(LoadedImage::Svg(Box::new(usvg::Tree::from_data(bytes, &USVG_OPTIONS)?)));
	}
	Ok(LoadedImage::Raster(image::load_from_memory(bytes)?.to_rgba8()))
}

/// Read an image from a file path, with the same restrictions as the webserver that previously served it to the frontend.
fn read_image_file(path: &str) -> Result<Vec<u8>, anyhow::Error> {
	let path = std::path::Path::new(path);
	if !crate::store::get_settings().value.developer {
		let prefix = crate::shared::config_dir().canonicalize()?;
		if !path.canonicalize().is_ok_and(|p| p.starts_with(&prefix)) {
			return Err(anyhow!("image path {} is outside of the config directory", path.display()));
		}
	}
	Ok(std::fs::read(path)?)
}

/// Resolve and load an action image, following the same rules as the frontend's previous `getImage` function.
fn load_image(image: Option<&str>, fallback: Option<&str>) -> Result<LoadedImage, anyhow::Error> {
	let use_fallback = || match fallback {
		Some(fallback) => load_image(Some(fallback), None),
		None => decode_image(ALERT_PNG),
	};

	let Some(image) = image.filter(|x| !x.is_empty()) else {
		return use_fallback();
	};

	if let Some(name) = image.strip_prefix("opendeck/") {
		return decode_image(builtin_image(name).ok_or_else(|| anyhow!("unknown built-in image {name}"))?);
	}

	let Some(data_uri) = image.strip_prefix("data:") else {
		return decode_image(&read_image_file(image)?);
	};

	let (header, data) = data_uri.split_once(',').ok_or_else(|| anyhow!("malformed data URI"))?;
	if header.split(';').any(|x| x == "base64") {
		let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
		let data = data.trim_end_matches(';');
		if data.is_empty() {
			return use_fallback();
		}
		decode_image(&base64::engine::general_purpose::STANDARD.decode(data)?)
	} else {
		let data = data.trim_end_matches(';');
		let decoded = urlencoding::decode(data).map(|x| x.into_owned()).unwrap_or_else(|_| data.to_owned());
		decode_image(decoded.as_bytes())
	}
}

fn rgba_to_pixmap(image: &image::RgbaImage) -> Option<Pixmap> {
	let mut pixmap = Pixmap::new(image.width(), image.height())?;
	for (pixel, source) in pixmap.pixels_mut().iter_mut().zip(image.pixels()) {
		let [r, g, b, a] = source.0;
		*pixel = tiny_skia::ColorU8::from_rgba(r, g, b, a).premultiply();
	}
	Some(pixmap)
}

/// Draw an image stretched to the given rectangle, like `CanvasRenderingContext2D.drawImage`.
fn draw_image(canvas: &mut Pixmap, image: &LoadedImage, x: f32, y: f32, width: f32, height: f32, transform: Transform) {
	if width < 1.0 || height < 1.0 {
		return;
	}
	match image {
		LoadedImage::Raster(raster) => {
			// Resample with a high quality filter first, like the canvas' "high" image smoothing quality.
			let resized = image::imageops::resize(raster, width.round() as u32, height.round() as u32, image::imageops::FilterType::CatmullRom);
			let Some(pixmap) = rgba_to_pixmap(&resized) else { return };
			let transform = transform.pre_translate(x, y).pre_scale(width / resized.width() as f32, height / resized.height() as f32);
			canvas.draw_pixmap(
				0,
				0,
				pixmap.as_ref(),
				&PixmapPaint {
					quality: FilterQuality::Bicubic,
					..Default::default()
				},
				transform,
				None,
			);
		}
		LoadedImage::Svg(tree) => {
			let size = tree.size();
			let transform = transform.pre_translate(x, y).pre_scale(width / size.width(), height / size.height());
			resvg::render(tree, transform, &mut canvas.as_mut());
		}
	}
}

fn escape_xml(text: &str) -> String {
	let mut escaped = String::with_capacity(text.len());
	for c in text.chars() {
		match c {
			'&' => escaped.push_str("&amp;"),
			'<' => escaped.push_str("&lt;"),
			'>' => escaped.push_str("&gt;"),
			'"' => escaped.push_str("&quot;"),
			'\'' => escaped.push_str("&apos;"),
			_ => escaped.push(c),
		}
	}
	escaped
}

/// Metrics of the font used for a title: the ascent (as a fraction of the font size) and the width of each line.
fn measure_text(family: &str, bold: bool, italic: bool, size: f32, lines: &[&str]) -> (f32, Vec<f32>) {
	let database = &USVG_OPTIONS.fontdb;
	let families = [fontdb::Family::Name(family), fontdb::Family::SansSerif];
	let query = fontdb::Query {
		families: &families,
		weight: if bold { fontdb::Weight::BOLD } else { fontdb::Weight::NORMAL },
		style: if italic { fontdb::Style::Italic } else { fontdb::Style::Normal },
		..Default::default()
	};
	let measured = database.query(&query).and_then(|id| {
		database.with_face_data(id, |data, index| {
			let face = ttf_parser::Face::parse(data, index).ok()?;
			let units = face.units_per_em() as f32;
			let ascent = face.ascender() as f32 / units;
			let widths = lines
				.iter()
				.map(|line| {
					line.chars()
						.filter_map(|c| face.glyph_index(c))
						.filter_map(|glyph| face.glyph_hor_advance(glyph))
						.map(|advance| advance as f32 / units * size)
						.sum()
				})
				.collect();
			Some((ascent, widths))
		})?
	});
	measured.unwrap_or_else(|| (0.8, lines.iter().map(|line| line.chars().count() as f32 * size * 0.5).collect()))
}

/// Build an SVG document containing the title of a state, laid out like the frontend's previous canvas renderer.
fn title_svg(state: &ActionState, width: f32, height: f32, scale: f32) -> Option<String> {
	let text = state.text_override.as_deref().filter(|x| !x.is_empty()).unwrap_or(&state.text);
	if text.is_empty() {
		return None;
	}

	let lines: Vec<&str> = text.split('\n').collect();
	let size = state.size.0 as f32 * 2.0 * scale;
	if size <= 0.0 {
		return None;
	}
	let bold = state.style.contains("Bold");
	let italic = state.style.contains("Italic");
	// The canvas ignores a line width of zero and keeps its default of one.
	let line_width = match state.stroke_size.0 as f32 * scale {
		w if w > 0.0 => w,
		_ => 1.0,
	};

	let (ascent, widths) = measure_text(&state.family, bold, italic, size, &lines);
	let x = width / 2.0;
	let count = lines.len() as f32;
	let top = match state.alignment.as_str() {
		"top" => line_width,
		"bottom" => height - size * count - line_width,
		_ => height / 2.0 - size * count * 0.5,
	};

	let mut svg = format!(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}"><g font-family="'{}', sans-serif" font-size="{size}" font-weight="{}" font-style="{}" text-anchor="middle" fill="{}" stroke="{}" stroke-width="{line_width}" stroke-linejoin="miter" stroke-miterlimit="10" paint-order="stroke" xml:space="preserve">"#,
		escape_xml(&state.family.replace('\'', "")),
		if bold { "bold" } else { "normal" },
		if italic { "italic" } else { "normal" },
		escape_xml(&state.colour),
		escape_xml(&state.stroke_colour),
	);
	for (index, line) in lines.iter().enumerate() {
		let line_top = top + size * index as f32;
		svg += &format!(r#"<text x="{x}" y="{}">{}</text>"#, line_top + ascent * size, escape_xml(line));
		if state.underline {
			let line_width = widths[index];
			svg += &format!(
				r#"<rect x="{}" y="{}" width="{}" height="9" fill="black" stroke="none"/><rect x="{}" y="{}" width="{line_width}" height="3" fill="{}" stroke="none"/>"#,
				x - line_width / 2.0 - 3.0,
				line_top + size,
				line_width + 6.0,
				x - line_width / 2.0,
				line_top + size + 4.0,
				escape_xml(&state.colour),
			);
		}
	}
	svg += "</g></svg>";
	Some(svg)
}

fn parse_colour(colour: &str) -> Option<tiny_skia::Color> {
	let hex = colour.trim().strip_prefix('#')?;
	let digits: Vec<u8> = hex.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect::<Option<_>>()?;
	let (r, g, b, a) = match digits.as_slice() {
		[r, g, b] => (r * 17, g * 17, b * 17, 255),
		[r, g, b, a] => (r * 17, g * 17, b * 17, a * 17),
		[r1, r2, g1, g2, b1, b2] => (r1 * 16 + r2, g1 * 16 + g2, b1 * 16 + b2, 255),
		[r1, r2, g1, g2, b1, b2, a1, a2] => (r1 * 16 + r2, g1 * 16 + g2, b1 * 16 + b2, a1 * 16 + a2),
		_ => return None,
	};
	Some(tiny_skia::Color::from_rgba8(r, g, b, a))
}

/// Render an action state to an RGB image, composited onto black as the frontend's JPEG export was.
pub fn render_state(state: &ActionState, fallback: Option<&str>, options: &RenderOptions) -> Result<image::RgbImage, anyhow::Error> {
	let (width, height) = (options.width as f32, options.height as f32);
	// Use the height for scale to handle rectangular infobar images.
	let scale = height / 144.0;
	let mut canvas = Pixmap::new(options.width, options.height).ok_or_else(|| anyhow!("invalid canvas size"))?;
	let transform = match options.rotation {
		0 => Transform::identity(),
		rotation => Transform::from_rotate_at(rotation as f32, width / 2.0, height / 2.0),
	};

	let mut show_alert = options.show_alert;
	let image_source = state.image_override.as_deref().unwrap_or(&state.image);
	match load_image(Some(image_source), fallback) {
		Ok(image) => {
			if !state.background_colour.starts_with("#000000")
				&& let Some(colour) = parse_colour(&state.background_colour)
				&& let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, width, height)
			{
				let mut paint = tiny_skia::Paint::default();
				paint.set_color(colour);
				canvas.fill_rect(rect, &paint, transform, None);
			}

			let image_scale = state.image_scale.max(10) as f32 / 100.0;
			let image_scale = if state.image_scale == 0 { 1.0 } else { image_scale };
			let (scaled_width, scaled_height) = (width * image_scale, height * image_scale);
			draw_image(
				&mut canvas,
				&image,
				(width - scaled_width) / 2.0,
				(height - scaled_height) / 2.0,
				scaled_width,
				scaled_height,
				transform,
			);
		}
		Err(error) => {
			log::debug!("Failed to load key image: {error:#}");
			show_alert = true;
		}
	}

	if state.show
		&& let Some(svg) = title_svg(state, width, height, scale)
	{
		match usvg::Tree::from_str(&svg, &USVG_OPTIONS) {
			Ok(tree) => resvg::render(&tree, transform, &mut canvas.as_mut()),
			Err(error) => log::warn!("Failed to render key title: {error}"),
		}
	}

	if options.show_ok {
		draw_image(&mut canvas, &decode_image(OK_PNG)?, 0.0, 0.0, width, height, transform);
	}
	if show_alert {
		draw_image(&mut canvas, &decode_image(ALERT_PNG)?, 0.0, 0.0, width, height, transform);
	}

	// Make the image smaller while the button is pressed.
	if options.pressed {
		let copy = canvas.clone();
		canvas.fill(tiny_skia::Color::TRANSPARENT);
		let margin = 0.1;
		let transform = Transform::from_translate(width * margin, height * margin).pre_scale(1.0 - margin * 2.0, 1.0 - margin * 2.0);
		canvas.draw_pixmap(
			0,
			0,
			copy.as_ref(),
			&PixmapPaint {
				quality: FilterQuality::Bicubic,
				..Default::default()
			},
			transform,
			None,
		);
	}

	// The pixels are premultiplied, so dropping the alpha channel composites the image onto black.
	let mut output = image::RgbImage::new(options.width, options.height);
	for (target, pixel) in output.pixels_mut().zip(canvas.pixels()) {
		*target = image::Rgb([pixel.red(), pixel.green(), pixel.blue()]);
	}
	Ok(output)
}

fn to_jpeg_data_uri(image: &image::RgbImage) -> Result<String, anyhow::Error> {
	let mut buffer = Vec::new();
	image::codecs::jpeg::JpegEncoder::new_with_quality(&mut Cursor::new(&mut buffer), 92).encode_image(image)?;
	Ok(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(&buffer)))
}

/// A slot to render. A `profile` of `None` means whichever profile is selected when the render happens.
#[derive(Clone, PartialEq, Eq)]
struct Target {
	device: String,
	profile: Option<String>,
	controller: String,
	position: u8,
}

static QUEUE: LazyLock<Mutex<VecDeque<Target>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
static NOTIFY: LazyLock<Notify> = LazyLock::new(Notify::new);
/// Keys that are held down, mapped to the profile that was selected when they were pressed.
static PRESSED: LazyLock<DashMap<(String, String, u8), String>> = LazyLock::new(DashMap::new);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Overlay {
	Ok,
	Alert,
}
static OVERLAYS: LazyLock<DashMap<String, (Overlay, u64)>> = LazyLock::new(DashMap::new);
static OVERLAY_GENERATION: AtomicU64 = AtomicU64::new(0);

fn pressed_key(context: &Context) -> (String, String, u8) {
	(context.device.clone(), context.controller.clone(), context.position)
}

fn is_pressed(context: &Context) -> bool {
	PRESSED.get(&pressed_key(context)).is_some_and(|profile| *profile == context.profile)
}

fn enqueue(target: Target) {
	let mut queue = QUEUE.lock().unwrap();
	if !queue.contains(&target) {
		queue.push_back(target);
	}
	drop(queue);
	NOTIFY.notify_one();
}

/// Request that a slot be rendered and written to its device, if its profile is selected.
pub fn request_render(context: &Context) {
	enqueue(Target {
		device: context.device.clone(),
		profile: Some(context.profile.clone()),
		controller: context.controller.clone(),
		position: context.position,
	});
}

/// Request that every slot of the selected profile of a device be rendered and written to the device.
pub fn request_device_render(device: &str) {
	let Some(info) = DEVICES.get(device) else { return };
	let controllers = [
		("Keypad", info.rows as u16 * info.columns as u16 + info.touchpoints as u16),
		("Encoder", info.encoders as u16),
		("Infobar", info.infobars as u16),
	];
	drop(info);
	for (controller, count) in controllers {
		for position in 0..count.min(u8::MAX as u16 + 1) {
			enqueue(Target {
				device: device.to_owned(),
				profile: None,
				controller: controller.to_owned(),
				position: position as u8,
			});
		}
	}
}

/// Request that every slot of every device be rendered, e.g. after a setting that affects rendering changed.
pub fn request_all_devices_render() {
	let devices: Vec<String> = DEVICES.iter().map(|x| x.key().clone()).collect();
	for device in devices {
		request_device_render(&device);
	}
}

/// Record whether a key is held down, so it can be drawn smaller while pressed.
pub fn set_pressed(context: &Context, pressed: bool) {
	let previous = if pressed {
		PRESSED.insert(pressed_key(context), context.profile.clone())
	} else {
		PRESSED.remove(&pressed_key(context)).map(|(_, profile)| profile)
	};
	if pressed || previous.is_some() {
		request_render(context);
	}
	// A key released after a profile switch was pressed in the previous profile, so redraw it there too.
	if let Some(profile) = previous.filter(|x| *x != context.profile) {
		request_render(&Context { profile, ..context.clone() });
	}
}

fn show_overlay(context: ActionContext, overlay: Overlay) {
	let generation = OVERLAY_GENERATION.fetch_add(1, Ordering::Relaxed);
	let key = context.to_string();
	OVERLAYS.insert(key.clone(), (overlay, generation));
	let context: Context = context.into();
	request_render(&context);
	tokio::spawn(async move {
		tokio::time::sleep(OVERLAY_DURATION).await;
		if OVERLAYS.remove_if(&key, |_, (_, current)| *current == generation).is_some() {
			request_render(&context);
		}
	});
}

/// Briefly show a check mark over an action, in response to a plugin's `showOk` event.
pub fn show_ok(context: ActionContext) {
	show_overlay(context, Overlay::Ok);
}

/// Briefly show a warning sign over an action, in response to a plugin's `showAlert` event.
pub fn show_alert(context: ActionContext) {
	show_overlay(context, Overlay::Alert);
}

/// The size of the image rendered for a slot, matching the canvas sizes previously used by the frontend.
fn canvas_size(context: &Context) -> (u32, u32) {
	if context.controller == "Infobar" {
		return (248, 58);
	}
	let large = DEVICES.get(&context.device).is_some_and(|x| x.id.starts_with("sd-") && x.rows == 4 && x.columns == 8);
	if large { (192, 192) } else { (144, 144) }
}

async fn render_target(target: Target) -> Result<(), anyhow::Error> {
	let (context, instance): (Context, Option<ActionInstance>) = {
		let mut locks = crate::store::profiles::acquire_locks_mut().await;
		let selected = locks.device_stores.get_selected_profile(&target.device)?;
		if target.profile.as_ref().is_some_and(|x| *x != selected) {
			return Ok(());
		}
		let context = Context {
			device: target.device,
			profile: selected,
			controller: target.controller,
			position: target.position,
		};
		let slot = crate::store::profiles::get_slot_mut(&context, &mut locks).await?.clone();
		(context, slot)
	};

	let image = match instance {
		None => None,
		Some(instance) => {
			let state = instance.states.get(instance.current_state as usize).cloned().ok_or_else(|| anyhow!("current state out of bounds"))?;
			let fallback = instance
				.action
				.states
				.get(instance.current_state as usize)
				.map(|x| x.image.clone())
				.unwrap_or_else(|| instance.action.icon.clone());
			let overlay = OVERLAYS.get(&instance.context.to_string()).map(|x| x.0);
			let (width, height) = canvas_size(&context);
			let options = RenderOptions {
				width,
				height,
				rotation: crate::store::get_settings().value.rotation,
				pressed: is_pressed(&context),
				show_ok: overlay == Some(Overlay::Ok),
				show_alert: overlay == Some(Overlay::Alert),
			};
			let rendered = tokio::task::spawn_blocking(move || render_state(&state, Some(&fallback), &options).and_then(|image| to_jpeg_data_uri(&image))).await??;
			Some(rendered)
		}
	};

	crate::events::outbound::devices::update_image(context, image).await.context("failed to write image to device")
}

/// Start the task that renders requested slots.
pub fn init_renderer() {
	tokio::spawn(async {
		loop {
			let next = QUEUE.lock().unwrap().pop_front();
			match next {
				Some(target) => {
					if let Err(error) = render_target(target).await {
						log::warn!("Failed to render key image: {error:#}");
					}
				}
				None => NOTIFY.notified().await,
			}
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	fn state(f: impl FnOnce(&mut ActionState)) -> ActionState {
		let mut state = ActionState::default();
		f(&mut state);
		state
	}

	fn options(width: u32, height: u32) -> RenderOptions {
		RenderOptions {
			width,
			height,
			rotation: 0,
			pressed: false,
			show_ok: false,
			show_alert: false,
		}
	}

	const SVG: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 10 10'%3E%3Ccircle cx='5' cy='5' r='4' fill='%2300aaff'/%3E%3C/svg%3E";

	fn cases() -> Vec<(&'static str, ActionState, RenderOptions)> {
		vec![
			(
				"builtin_bottom",
				state(|s| {
					s.image = "opendeck/multi-action.png".into();
					s.text = "Hello\nWorld".into();
					s.alignment = "bottom".into();
				}),
				options(144, 144),
			),
			(
				"svg_top_bold_underline",
				state(|s| {
					s.image = SVG.into();
					s.background_colour = "#ff0000".into();
					s.image_scale = 70;
					s.text = "Top".into();
					s.alignment = "top".into();
					s.style = "Bold Italic".into();
					s.underline = true;
				}),
				options(144, 144),
			),
			(
				"pressed_ok_rotated",
				state(|s| {
					s.image = "opendeck/toggle-action.png".into();
					s.text = "Mid".into();
				}),
				RenderOptions {
					pressed: true,
					show_ok: true,
					rotation: 90,
					..options(144, 144)
				},
			),
			("missing_image", state(|s| s.image = "data:image/png;base64,".into()), options(144, 144)),
			(
				"infobar",
				state(|s| {
					s.image = "opendeck/cube.png".into();
					s.text = "Infobar".into();
				}),
				options(248, 58),
			),
		]
	}

	#[test]
	fn renders_states() {
		let output = std::env::var("RENDERER_TEST_OUTPUT").ok();
		for (name, state, options) in cases() {
			let image = render_state(&state, None, &options).unwrap();
			assert_eq!((image.width(), image.height()), (options.width, options.height));
			assert!(image.pixels().any(|p| p.0 != [0, 0, 0]), "{name} rendered an empty image");
			if let Some(output) = &output {
				image.save(std::path::Path::new(output).join(format!("{name}.png"))).unwrap();
			}
		}
	}

	#[test]
	fn missing_image_falls_back_to_alert() {
		assert!(load_image(Some(""), None).is_ok());
		assert!(load_image(Some("data:image/png;base64,"), Some("opendeck/cube.png")).is_ok());
		assert!(load_image(Some("opendeck/does-not-exist.png"), None).is_err());
	}
}
