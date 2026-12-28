use std::collections::BTreeSet;

use cpal::{
    traits::{DeviceTrait, HostTrait},
    Device, Error, Host, SupportedStreamConfigRange,
};
use log::{debug, warn};

#[derive(Debug, Clone)]
pub struct DeviceSummary {
    pub name: String,
    pub id: String,
    pub details: Option<String>,
    pub is_default: bool,
    pub channels: Vec<u16>,
    pub sample_rate_ranges: Vec<(u32, u32)>,
    pub sample_formats: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DeviceList {
    pub host_name: String,
    pub inputs: Vec<DeviceSummary>,
    pub outputs: Vec<DeviceSummary>,
}

pub fn list_devices() -> Result<DeviceList, Error> {
    let host = cpal::default_host();
    let host_name = host.id().name().to_string();

    let inputs = collect_direction(&host, Direction::Input)?;
    let outputs = collect_direction(&host, Direction::Output)?;

    Ok(DeviceList {
        host_name,
        inputs,
        outputs,
    })
}

pub fn print_devices(list: &DeviceList) {
    println!("Host de áudio: {}", list.host_name);
    println!();
    print_section("Entradas (microfones / fontes)", &list.inputs);
    println!();
    print_section("Saídas (alto-falantes / fones)", &list.outputs);
}

#[derive(Copy, Clone)]
enum Direction {
    Input,
    Output,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Direction::Input => "entrada",
            Direction::Output => "saída",
        }
    }
}

fn collect_direction(host: &Host, direction: Direction) -> Result<Vec<DeviceSummary>, Error> {
    let default_id = match direction {
        Direction::Input => host.default_input_device(),
        Direction::Output => host.default_output_device(),
    }
    .and_then(|dev| dev.id().ok());

    let devices = match direction {
        Direction::Input => host.input_devices()?,
        Direction::Output => host.output_devices()?,
    };

    let mut summaries = Vec::new();
    for device in devices {
        match summarize_device(&device, default_id.as_ref(), direction) {
            Ok(summary) => summaries.push(summary),
            Err(err) => {
                let fallback = device
                    .id()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|_| "<desconhecido>".to_string());
                warn!(
                    "Ignorando dispositivo de {} '{}': {}",
                    direction.label(),
                    fallback,
                    err
                );
            }
        }
    }

    Ok(summaries)
}

fn summarize_device(
    device: &Device,
    default_id: Option<&cpal::DeviceId>,
    direction: Direction,
) -> Result<DeviceSummary, Error> {
    let id_val = device.id()?;
    let desc = device.description()?;
    let name = desc.name().to_string();
    let details = {
        let lines: Vec<&str> = desc
            .extended()
            .filter(|line| *line != name.as_str())
            .collect();
        if lines.is_empty() {
            None
        } else {
            Some(lines.join(" | "))
        }
    };
    let is_default = default_id.is_some_and(|def| def == &id_val);

    let configs: Vec<SupportedStreamConfigRange> = match direction {
        Direction::Input => match device.supported_input_configs() {
            Ok(iter) => iter.collect(),
            Err(err) => {
                debug!(
                    "Falha ao consultar configs de {} '{}': {}",
                    direction.label(),
                    name,
                    err
                );
                Vec::new()
            }
        },
        Direction::Output => match device.supported_output_configs() {
            Ok(iter) => iter.collect(),
            Err(err) => {
                debug!(
                    "Falha ao consultar configs de {} '{}': {}",
                    direction.label(),
                    name,
                    err
                );
                Vec::new()
            }
        },
    };

    let mut channels = BTreeSet::new();
    let mut rates = BTreeSet::new();
    let mut formats = BTreeSet::new();

    for cfg in configs {
        channels.insert(cfg.channels());
        rates.insert((cfg.min_sample_rate(), cfg.max_sample_rate()));
        formats.insert(cfg.sample_format().to_string());
    }

    Ok(DeviceSummary {
        name,
        id: id_val.to_string(),
        details,
        is_default,
        channels: channels.into_iter().collect(),
        sample_rate_ranges: rates.into_iter().collect(),
        sample_formats: formats.into_iter().collect(),
    })
}

fn print_section(title: &str, devices: &[DeviceSummary]) {
    println!("=== {title} ({}) ===", devices.len());
    if devices.is_empty() {
        println!("  (nenhum dispositivo encontrado)");
        return;
    }

    for (idx, dev) in devices.iter().enumerate() {
        let marker = if dev.is_default { " [padrão]" } else { "" };
        println!("  [{idx}] {}{marker}", dev.name);
        if dev.id != dev.name {
            println!("      id: {}", dev.id);
        }
        if let Some(details) = &dev.details {
            println!("      info: {details}");
        }
        let ch = format_channels(&dev.channels);
        let rates = if dev.sample_rate_ranges.is_empty() {
            "indisponível".to_string()
        } else {
            dev.sample_rate_ranges
                .iter()
                .map(|(min, max)| {
                    if min == max {
                        format!("{min} Hz")
                    } else {
                        format!("{min}-{max} Hz")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let fmts = if dev.sample_formats.is_empty() {
            "indisponível".to_string()
        } else {
            dev.sample_formats.join(", ")
        };
        println!("      canais: {ch} | taxas: {rates} | formatos: {fmts}");
    }
}

fn format_channels(channels: &[u16]) -> String {
    if channels.is_empty() {
        return "indisponível".to_string();
    }
    let mut parts = Vec::new();
    let mut start = channels[0];
    let mut end = channels[0];
    for &c in &channels[1..] {
        if c == end + 1 {
            end = c;
        } else {
            parts.push(if start == end {
                format!("{start}")
            } else {
                format!("{start}-{end}")
            });
            start = c;
            end = c;
        }
    }
    parts.push(if start == end {
        format!("{start}")
    } else {
        format!("{start}-{end}")
    });
    parts.join(", ")
}

