use cpal::traits::{DeviceTrait, HostTrait};
use cpal::Device;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputDeviceInfo {
    pub name: String,
    pub channels: u16,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputDeviceInfo {
    pub name: String,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDevicesInfo {
    pub inputs: Vec<InputDeviceInfo>,
    pub outputs: Vec<OutputDeviceInfo>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

pub fn list_audio_devices() -> Result<AudioDevicesInfo, String> {
    let host = cpal::default_host();
    let default_input = host
        .default_input_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));
    let default_output = host
        .default_output_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

    let mut inputs = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for dev in devs {
            if let (Ok(desc), Ok(cfg)) = (dev.description(), dev.default_input_config()) {
                inputs.push(InputDeviceInfo {
                    name: desc.name().to_string(),
                    channels: cfg.channels(),
                    sample_rate: cfg.sample_rate(),
                });
            }
        }
    }

    let mut outputs = Vec::new();
    if let Ok(devs) = host.output_devices() {
        for dev in devs {
            if let (Ok(desc), Ok(cfg)) = (dev.description(), dev.default_output_config()) {
                outputs.push(OutputDeviceInfo {
                    name: desc.name().to_string(),
                    sample_rate: cfg.sample_rate(),
                });
            }
        }
    }

    Ok(AudioDevicesInfo {
        inputs,
        outputs,
        default_input,
        default_output,
    })
}

pub fn find_input_device(name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
    if let Some(target) = name.filter(|s| !s.is_empty()) {
        if let Ok(devs) = host.input_devices() {
            for d in devs {
                if d.description().ok().as_ref().map(|desc| desc.name()) == Some(target) {
                    return Ok(d);
                }
            }
        }
    }
    host.default_input_device()
        .ok_or_else(|| "Не найдено устройство аудиовхода".to_string())
}

pub fn find_output_device(name: Option<&str>) -> Result<Device, String> {
    let host = cpal::default_host();
    if let Some(target) = name.filter(|s| !s.is_empty()) {
        if let Ok(devs) = host.output_devices() {
            for d in devs {
                if d.description().ok().as_ref().map(|desc| desc.name()) == Some(target) {
                    return Ok(d);
                }
            }
        }
    }
    host.default_output_device()
        .ok_or_else(|| "Не найдено устройство аудиовыхода".to_string())
}
