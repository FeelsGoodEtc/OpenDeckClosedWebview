use super::{ContextEvent, PayloadEvent};

use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub struct OpenUrlEvent {
	pub url: String,
}

pub async fn open_url(event: PayloadEvent<OpenUrlEvent>) -> Result<(), anyhow::Error> {
	log::debug!("Opening URL {}", event.payload.url);
	open::that_detached(event.payload.url)?;
	Ok(())
}

#[derive(Deserialize)]
pub struct LogMessageEvent {
	pub message: String,
}

pub async fn log_message(uuid: Option<&str>, mut event: PayloadEvent<LogMessageEvent>) -> Result<(), anyhow::Error> {
	if let Some(uuid) = uuid
		&& let Ok(manifest) = crate::plugins::manifest::read_manifest(&crate::shared::config_dir().join("plugins").join(uuid))
	{
		event.payload.message = format!("[{}] {}", manifest.name, event.payload.message);
	}
	log::info!("{}", event.payload.message.trim());
	Ok(())
}

pub async fn show_alert(event: ContextEvent) -> Result<(), anyhow::Error> {
	crate::events::frontend::emit_to_main("show_alert", event.context.clone());
	crate::renderer::show_alert(event.context);
	Ok(())
}

pub async fn show_ok(event: ContextEvent) -> Result<(), anyhow::Error> {
	crate::events::frontend::emit_to_main("show_ok", event.context.clone());
	crate::renderer::show_ok(event.context);
	Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SwitchProfileEvent {
	device: String,
	profile: String,
}

pub async fn switch_profile(event: SwitchProfileEvent) -> Result<(), anyhow::Error> {
	crate::events::frontend::profiles::switch_profile(event.device, event.profile).await
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DeviceBrightnessEvent {
	action: String,
	value: u8,
}

pub async fn device_brightness(event: DeviceBrightnessEvent) -> Result<(), anyhow::Error> {
	let mut store = crate::store::SETTINGS_MUT.lock().await;
	let current = store.value.brightness as i16;
	let value = match event.action.as_str() {
		"increase" => current + event.value as i16,
		"decrease" => current - event.value as i16,
		_ => event.value as i16,
	};
	store.value.brightness = value.clamp(0, 100) as u8;
	store.save()?;
	let brightness = store.value.brightness;
	crate::events::frontend::emit_to_main("settings", &store.value);
	drop(store);

	crate::events::outbound::devices::set_brightness(brightness).await
}
