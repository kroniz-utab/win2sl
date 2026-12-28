use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::error::CodecError;
use crate::time::{TzOffset, WinCalendarTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SensorUnit {
    VelocityMs,
    AccelerationMs2,
    DisplacementM,
}

impl SensorUnit {
    pub fn parse(raw: &str) -> Result<Self, CodecError> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("m/s") || s == "*" {
            Ok(Self::VelocityMs)
        } else if s.eq_ignore_ascii_case("m/s/s") || s.eq_ignore_ascii_case("m/s**2") {
            Ok(Self::AccelerationMs2)
        } else if s.eq_ignore_ascii_case("m") {
            Ok(Self::DisplacementM)
        } else {
            Err(CodecError::InvalidChannelTable {
                line: 0,
                reason: format!("unsupported sensor unit '{raw}'"),
            })
        }
    }

    pub const fn stationxml_unit(self) -> &'static str {
        match self {
            Self::VelocityMs => "M/S",
            Self::AccelerationMs2 => "M/S**2",
            Self::DisplacementM => "M",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SensorCalibration {
    pub sensitivity: f64,
    pub unit: SensorUnit,
    pub period_s: f64,
    pub damping: f64,
    pub preamp_gain_db: f64,
    pub adc_v_per_lsb: f64,
    pub p_corr_s: f64,
    pub s_corr_s: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Coordinates {
    pub latitude: f64,
    pub longitude: f64,
    pub elevation_m: f64,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChannelEntry {
    pub channel_id: u16,
    pub record_flag: u8,
    pub delay_ms: i32,
    pub raw_station: String,
    pub raw_component: String,
    pub monitor_exp: i32,
    pub ad_bits: u16,
    pub calibration: Option<SensorCalibration>,
    pub coordinates: Option<Coordinates>,
    pub explicit_network: Option<String>,
    pub explicit_station: Option<String>,
    pub explicit_location: Option<String>,
    pub explicit_channel: Option<String>,
    pub start_epoch_ns: Option<i64>,
    pub end_epoch_ns: Option<i64>,
    pub comment: String,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ResolvedChannel {
    pub channel_id: u16,
    pub network: String,
    pub station: String,
    pub location: String,
    pub channel: String,
    pub azimuth_deg: f64,
    pub dip_deg: f64,
    pub calibration: Option<SensorCalibration>,
    pub coordinates: Option<Coordinates>,
    pub warnings: Vec<String>,
}

impl ResolvedChannel {
    pub fn seed_string(&self) -> String {
        format!(
            "{}.{}.{}.{}",
            self.network, self.station, self.location, self.channel
        )
    }

    pub fn legacy_station_id(&self) -> String {
        format!("{}.{}", self.network, self.station)
    }

    #[cfg(feature = "mseed")]
    pub fn to_source_id(&self) -> Result<crust_mseed::SourceId, CodecError> {
        Ok(crust_mseed::SourceId::from_nslc(
            &self.network,
            &self.station,
            &self.location,
            &self.channel,
        )?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMappingOptions {
    pub default_network: String,
    pub default_location: String,
    pub net_map: HashMap<String, String>,
    pub comp_map: HashMap<String, String>,
}

impl Default for ChannelMappingOptions {
    fn default() -> Self {
        Self {
            default_network: "XX".to_string(),
            default_location: String::new(),
            net_map: HashMap::new(),
            comp_map: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChannelTable {
    entries: Vec<ChannelEntry>,
    index: HashMap<u16, Vec<usize>>,
}

impl PartialEq for ChannelTable {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl ChannelTable {
    pub fn from_entries(entries: Vec<ChannelEntry>) -> Self {
        Self::from_entries_indexed(entries)
    }

    fn from_entries_indexed(entries: Vec<ChannelEntry>) -> Self {
        let mut index: HashMap<u16, Vec<usize>> = HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            index.entry(entry.channel_id).or_default().push(idx);
        }
        Self { entries, index }
    }

    pub fn entries(&self) -> &[ChannelEntry] {
        &self.entries
    }

    pub fn parse_win2sl_map_bytes(bytes: &[u8]) -> Result<Self, CodecError> {
        let text = String::from_utf8_lossy(bytes);
        let mut entries = Vec::new();
        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let cols: Vec<&str> = line.split_whitespace().collect();
            let (channel_id, net, sta, loc, cha) = match cols.as_slice() {
                [hex_col, target_col] => {
                    let channel_id = parse_hex_channel_id(hex_col, line_no)?;
                    let (net, sta, loc, cha) = parse_two_col_map_target(target_col, line_no)?;
                    (channel_id, Some(net), sta, Some(loc), cha)
                }
                [hex_col, sta_col, cha_col] => {
                    let channel_id = parse_hex_channel_id(hex_col, line_no)?;
                    let (net, sta, loc, cha) = parse_map_target(sta_col, cha_col, line_no)?;
                    (channel_id, net, sta, loc, cha)
                }
                _ => {
                    return Err(CodecError::InvalidChannelTable {
                        line: line_no,
                        reason: format!(
                            "expected 2 or 3 columns in win2sl.map, got {}",
                            cols.len()
                        ),
                    });
                }
            };
            entries.push(ChannelEntry {
                channel_id,
                record_flag: 1,
                delay_ms: 0,
                raw_station: sta.clone(),
                raw_component: cha.clone(),
                monitor_exp: 0,
                ad_bits: 0,
                calibration: None,
                coordinates: None,
                explicit_network: net,
                explicit_station: Some(sta),
                explicit_location: loc,
                explicit_channel: Some(cha),
                start_epoch_ns: None,
                end_epoch_ns: None,
                comment: String::new(),
            });
        }
        Ok(Self::from_entries_indexed(entries))
    }

    pub fn parse_ch_bytes(bytes: &[u8]) -> Result<Self, CodecError> {
        // Decode lossily because real ERI/NIED .ch tables carry EUC-JP/Shift-JIS descriptions.
        let text = String::from_utf8_lossy(bytes);
        let mut entries = Vec::new();
        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() < 13 {
                return Err(CodecError::InvalidChannelTable {
                    line: line_no,
                    reason: format!("expected at least 13 columns in .ch, got {}", cols.len()),
                });
            }
            let channel_id = parse_hex_channel_id(cols[0], line_no)?;
            let record_flag = parse_i32_col(cols[1], line_no, "record")? as u8;
            let delay_ms = parse_i32_col(cols[2], line_no, "delay")?;

            // ERI tables may insert an extra numeric column before the station name.
            let offset = detect_eri_extra_column(&cols);
            if cols.len() < 13 + offset {
                return Err(CodecError::InvalidChannelTable {
                    line: line_no,
                    reason: "truncated ERI extra-column .ch row".to_string(),
                });
            }
            let raw_station = cols[3 + offset].to_string();
            let raw_component = cols[4 + offset].to_string();
            let monitor_exp = parse_star_i32(cols[5 + offset], 0, line_no, "scale")?;
            let ad_bits = parse_star_i32(cols[6 + offset], 0, line_no, "bits")? as u16;
            let sensitivity = parse_star_f64(cols[7 + offset], 1.0, line_no, "sensitivity")?;
            let unit = SensorUnit::parse(cols[8 + offset]).map_err(|e| with_line(e, line_no))?;
            let period_s = parse_star_f64(cols[9 + offset], 0.0, line_no, "period")?;
            let damping = parse_star_f64(cols[10 + offset], 0.7, line_no, "damping")?;
            let preamp_gain_db = parse_star_f64(cols[11 + offset], 0.0, line_no, "gain_db")?;
            let adc_v_per_lsb = parse_star_f64(cols[12 + offset], 1.0, line_no, "adc_lsb")?;

            let mut p_corr_s = 0.0;
            let mut s_corr_s = 0.0;
            let coordinates = if cols.len() >= 16 + offset {
                let lat = parse_opt_f64(cols[13 + offset]);
                let lon = parse_opt_f64(cols[14 + offset]);
                let elev = parse_opt_f64(cols[15 + offset]);
                if cols.len() >= 18 + offset {
                    p_corr_s = parse_opt_f64(cols[16 + offset]).unwrap_or(0.0);
                    s_corr_s = parse_opt_f64(cols[17 + offset]).unwrap_or(0.0);
                }
                match (lat, lon, elev) {
                    (Some(latitude), Some(longitude), Some(elevation_m)) => Some(Coordinates {
                        latitude,
                        longitude,
                        elevation_m,
                    }),
                    _ => None,
                }
            } else {
                None
            };

            let tail_start = (18 + offset).min(cols.len());
            let (start_epoch_ns, end_epoch_ns, comment) =
                parse_epoch_tokens(&cols[tail_start..], line_no)?;

            entries.push(ChannelEntry {
                channel_id,
                record_flag,
                delay_ms,
                raw_station,
                raw_component,
                monitor_exp,
                ad_bits,
                calibration: Some(SensorCalibration {
                    sensitivity,
                    unit,
                    period_s,
                    damping,
                    preamp_gain_db,
                    adc_v_per_lsb,
                    p_corr_s,
                    s_corr_s,
                }),
                coordinates,
                explicit_network: None,
                explicit_station: None,
                explicit_location: None,
                explicit_channel: None,
                start_epoch_ns,
                end_epoch_ns,
                comment,
            });
        }

        let mut table = Self::from_entries_indexed(entries);
        table.inherit_sibling_coordinates();
        Ok(table)
    }

    pub fn from_files(
        ch_paths: &[impl AsRef<Path>],
        map_path: Option<&Path>,
    ) -> Result<Self, CodecError> {
        let mut ch_tables = Vec::with_capacity(ch_paths.len());
        for path in ch_paths {
            let bytes = std::fs::read(path)?;
            ch_tables.push(Self::parse_ch_bytes(&bytes)?);
        }
        let merged_ch = Self::concat(ch_tables);
        if let Some(mp) = map_path {
            let bytes = std::fs::read(mp)?;
            let map_table = Self::parse_win2sl_map_bytes(&bytes)?;
            Ok(Self::merge_with_map_precedence(merged_ch, map_table))
        } else {
            Ok(merged_ch)
        }
    }

    pub fn concat(tables: impl IntoIterator<Item = Self>) -> Self {
        let mut entries = Vec::new();
        for t in tables {
            entries.extend(t.entries);
        }
        let mut merged = Self::from_entries_indexed(entries);
        merged.inherit_sibling_coordinates();
        merged
    }

    pub fn merge_with_map_precedence(ch_table: Self, map_table: Self) -> Self {
        let mut map_by_id: HashMap<u16, &ChannelEntry> = HashMap::new();
        for entry in &map_table.entries {
            map_by_id.insert(entry.channel_id, entry);
        }

        let mut out = Vec::with_capacity(ch_table.entries.len() + map_table.entries.len());
        let mut seen_ids = HashSet::with_capacity(ch_table.entries.len());
        for mut ch_entry in ch_table.entries {
            seen_ids.insert(ch_entry.channel_id);
            if let Some(m) = map_by_id.get(&ch_entry.channel_id) {
                ch_entry.explicit_network = m.explicit_network.clone();
                ch_entry.explicit_station = m.explicit_station.clone();
                ch_entry.explicit_location = m.explicit_location.clone();
                ch_entry.explicit_channel = m.explicit_channel.clone();
            }
            out.push(ch_entry);
        }
        for map_entry in map_table.entries {
            if !seen_ids.contains(&map_entry.channel_id) {
                out.push(map_entry);
            }
        }
        Self::from_entries_indexed(out)
    }

    pub fn inherit_sibling_coordinates(&mut self) {
        let mut coords_by_station: HashMap<String, Coordinates> = HashMap::new();
        for entry in &self.entries {
            if let Some(coords) = entry.coordinates {
                let comp = entry.raw_component.as_str();
                if matches!(comp, "U" | "UD" | "Z" | "wU" | "AZ")
                    || !coords_by_station.contains_key(&entry.raw_station)
                {
                    coords_by_station.insert(entry.raw_station.clone(), coords);
                }
            }
        }
        for entry in &mut self.entries {
            if entry.coordinates.is_none()
                && let Some(coords) = coords_by_station.get(&entry.raw_station)
            {
                entry.coordinates = Some(*coords);
            }
        }
    }

    pub fn resolve(
        &self,
        channel_id: u16,
        sample_rate_hz: f64,
        timestamp_ns: Option<i64>,
        opts: &ChannelMappingOptions,
    ) -> Option<ResolvedChannel> {
        let indices = self.index.get(&channel_id)?;
        let entry = indices
            .iter()
            .map(|&idx| &self.entries[idx])
            .find(|e| match timestamp_ns {
                Some(ts) => {
                    e.start_epoch_ns.is_none_or(|s| ts >= s)
                        && e.end_epoch_ns.is_none_or(|end| ts <= end)
                }
                None => true,
            })?;
        Some(resolve_entry(entry, sample_rate_hz, opts))
    }

    pub fn resolve_all(
        &self,
        sample_rates: &HashMap<u16, f64>,
        default_sample_rate_hz: f64,
        opts: &ChannelMappingOptions,
    ) -> Vec<ResolvedChannel> {
        self.entries
            .iter()
            .map(|e| {
                let sr = sample_rates
                    .get(&e.channel_id)
                    .copied()
                    .unwrap_or(default_sample_rate_hz);
                resolve_entry(e, sr, opts)
            })
            .collect()
    }
}

fn resolve_entry(
    entry: &ChannelEntry,
    sample_rate_hz: f64,
    opts: &ChannelMappingOptions,
) -> ResolvedChannel {
    let mut warnings = Vec::new();
    let (parsed_net, parsed_sta) = split_station_prefix(&entry.raw_station);
    let network = if let Some(net) = &entry.explicit_network {
        net.clone()
    } else if let Some(prefix) = parsed_net {
        if let Some(mapped) = opts.net_map.get(&prefix) {
            mapped.clone()
        } else if prefix.len() == 2 {
            prefix
        } else {
            warnings.push(format!(
                "channel {:04X}: station prefix '{}' is not 2 chars; using default network '{}'",
                entry.channel_id, prefix, opts.default_network
            ));
            opts.default_network.clone()
        }
    } else {
        if opts.default_network == "XX" {
            warnings.push(format!(
                "channel {:04X}: missing network prefix; using default network '{}'",
                entry.channel_id, opts.default_network
            ));
        }
        opts.default_network.clone()
    };

    let station = entry
        .explicit_station
        .clone()
        .unwrap_or_else(|| parsed_sta.chars().take(5).collect());
    let location = entry
        .explicit_location
        .clone()
        .unwrap_or_else(|| opts.default_location.clone());

    let (raw_orient, raw_az, raw_dip) = orientation_from_component(&entry.raw_component);
    let channel = if let Some(cha) = &entry.explicit_channel {
        cha.clone()
    } else if let Some(mapped) = opts.comp_map.get(&entry.raw_component) {
        mapped.clone()
    } else {
        derive_seed_channel(
            sample_rate_hz,
            entry.calibration.as_ref(),
            raw_orient,
            entry.channel_id,
            &mut warnings,
        )
    };
    let (azimuth_deg, dip_deg) =
        if entry.explicit_channel.is_some() || opts.comp_map.contains_key(&entry.raw_component) {
            match channel.chars().last().map(|c| c.to_ascii_uppercase()) {
                Some('N') => (0.0, 0.0),
                Some('E') => (90.0, 0.0),
                Some('Z') => (
                    0.0,
                    if entry.raw_component == "D" {
                        90.0
                    } else {
                        -90.0
                    },
                ),
                _ => (raw_az, raw_dip),
            }
        } else {
            (raw_az, raw_dip)
        };

    ResolvedChannel {
        channel_id: entry.channel_id,
        network,
        station,
        location,
        channel,
        azimuth_deg,
        dip_deg,
        calibration: entry.calibration.clone(),
        coordinates: entry.coordinates,
        warnings,
    }
}

fn split_station_prefix(raw: &str) -> (Option<String>, String) {
    if let Some((prefix, sta)) = raw.split_once('.') {
        (Some(prefix.to_string()), sta.to_string())
    } else {
        (None, raw.to_string())
    }
}

fn orientation_from_component(comp: &str) -> (char, f64, f64) {
    match comp {
        "U" | "UD" | "Z" | "wU" | "AZ" | "SHZ" | "BHZ" | "HHZ" | "EHZ" | "HNZ" => ('Z', 0.0, -90.0),
        "D" => ('Z', 0.0, 90.0),
        "N" | "NS" | "wN" | "AN" | "X" | "SHN" | "BHN" | "HHN" | "EHN" | "HNN" => ('N', 0.0, 0.0),
        "E" | "EW" | "wE" | "AE" | "Y" | "SHE" | "BHE" | "HHE" | "EHE" | "HNE" => ('E', 90.0, 0.0),
        other => {
            let last = other
                .chars()
                .last()
                .map(|c| c.to_ascii_uppercase())
                .filter(|c| matches!(c, 'Z' | 'N' | 'E'))
                .unwrap_or('Z');
            match last {
                'N' => ('N', 0.0, 0.0),
                'E' => ('E', 90.0, 0.0),
                _ => ('Z', 0.0, -90.0),
            }
        }
    }
}

fn derive_seed_channel(
    sr: f64,
    cal: Option<&SensorCalibration>,
    orient: char,
    channel_id: u16,
    warnings: &mut Vec<String>,
) -> String {
    let period_s = cal.map_or(1.0, |c| c.period_s);
    let unit = cal.map_or(SensorUnit::VelocityMs, |c| c.unit);
    let broadband = period_s >= 10.0;
    let instrument = match unit {
        SensorUnit::VelocityMs => 'H',
        SensorUnit::AccelerationMs2 => 'N',
        SensorUnit::DisplacementM => {
            warnings.push(format!(
                "channel {channel_id:04X}: displacement unit 'm' normalized to instrument 'H'"
            ));
            'H'
        }
    };
    let band = if sr >= 80.0 {
        if broadband || unit == SensorUnit::AccelerationMs2 {
            'H'
        } else {
            'E'
        }
    } else if sr >= 10.0 {
        if broadband || unit == SensorUnit::AccelerationMs2 {
            'B'
        } else {
            'S'
        }
    } else if sr >= 1.0 {
        'L'
    } else {
        'V'
    };
    format!("{band}{instrument}{orient}")
}

fn detect_eri_extra_column(cols: &[&str]) -> usize {
    if cols.len() < 14 {
        return 0;
    }
    let unit_at_8 = SensorUnit::parse(cols[8]).is_ok();
    let unit_at_9 = SensorUnit::parse(cols[9]).is_ok();
    if !unit_at_8 && unit_at_9 {
        return 1;
    }
    if unit_at_8 && !unit_at_9 {
        return 0;
    }
    // When both columns look wildcarded, distinguish numeric station codes from extra ERI index tokens.
    usize::from(is_numeric_token(cols[3]) && cols[5] != "*" && cols[5].parse::<i32>().is_err())
}

fn parse_hex_channel_id(token: &str, line: usize) -> Result<u16, CodecError> {
    let cleaned = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
        .unwrap_or(token);
    u16::from_str_radix(cleaned, 16).map_err(|_| CodecError::InvalidChannelTable {
        line,
        reason: format!("invalid hex channel id '{token}'"),
    })
}

fn parse_two_col_map_target(
    target_col: &str,
    line: usize,
) -> Result<(String, String, String, String), CodecError> {
    let parts: Vec<&str> = target_col.split('.').collect();
    match parts.as_slice() {
        [net, sta, loc, cha] if !net.is_empty() && !sta.is_empty() && !cha.is_empty() => Ok((
            (*net).to_string(),
            (*sta).to_string(),
            (*loc).to_string(),
            (*cha).to_string(),
        )),
        _ => Err(CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid 2-column target '{target_col}'; expected NET.STA.LOC.CHA"),
        }),
    }
}

fn parse_map_target(
    sta_col: &str,
    cha_col: &str,
    line: usize,
) -> Result<(Option<String>, String, Option<String>, String), CodecError> {
    let parts: Vec<&str> = sta_col.split('.').collect();
    match parts.as_slice() {
        [sta] => Ok((None, (*sta).to_string(), None, cha_col.to_string())),
        [net, sta] => Ok((
            Some((*net).to_string()),
            (*sta).to_string(),
            None,
            cha_col.to_string(),
        )),
        [net, sta, loc] => Ok((
            Some((*net).to_string()),
            (*sta).to_string(),
            Some((*loc).to_string()),
            cha_col.to_string(),
        )),
        [net, sta, loc, cha] => Ok((
            Some((*net).to_string()),
            (*sta).to_string(),
            Some((*loc).to_string()),
            (*cha).to_string(),
        )),
        _ => Err(CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid station target '{sta_col}'"),
        }),
    }
}

fn parse_epoch_tokens(
    tokens: &[&str],
    line: usize,
) -> Result<(Option<i64>, Option<i64>, String), CodecError> {
    let mut start_epoch_ns = None;
    let mut end_epoch_ns = None;
    let mut comment_parts = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];
        if let Some(val) = tok.strip_prefix("--start=") {
            start_epoch_ns = Some(parse_epoch_str(val, line)?);
        } else if tok == "--start" && i + 1 < tokens.len() {
            start_epoch_ns = Some(parse_epoch_str(tokens[i + 1], line)?);
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--end=") {
            end_epoch_ns = Some(parse_epoch_str(val, line)?);
        } else if tok == "--end" && i + 1 < tokens.len() {
            end_epoch_ns = Some(parse_epoch_str(tokens[i + 1], line)?);
            i += 1;
        } else {
            comment_parts.push(tok);
        }
        i += 1;
    }
    Ok((start_epoch_ns, end_epoch_ns, comment_parts.join(" ")))
}

fn parse_epoch_str(raw: &str, line: usize) -> Result<i64, CodecError> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() != 8 && digits.len() != 14 {
        return Err(CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid epoch timestamp '{raw}'"),
        });
    }
    let year: i32 = digits[0..4]
        .parse()
        .map_err(|_| CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid year in '{raw}'"),
        })?;
    let month: u8 = digits[4..6]
        .parse()
        .map_err(|_| CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid month in '{raw}'"),
        })?;
    let day: u8 = digits[6..8]
        .parse()
        .map_err(|_| CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid day in '{raw}'"),
        })?;
    let (hour, minute, second) = if digits.len() == 14 {
        (
            digits[8..10].parse().unwrap_or(99),
            digits[10..12].parse().unwrap_or(99),
            digits[12..14].parse().unwrap_or(99),
        )
    } else {
        (0, 0, 0)
    };
    let cal = WinCalendarTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        subsec_ns: 0,
    };
    cal.to_unix_nanos(TzOffset::UTC)
        .map_err(|e| with_line(e, line))
}

fn is_numeric_token(s: &str) -> bool {
    !s.is_empty() && s.parse::<f64>().is_ok()
}

fn parse_i32_col(s: &str, line: usize, name: &str) -> Result<i32, CodecError> {
    s.parse().map_err(|_| CodecError::InvalidChannelTable {
        line,
        reason: format!("invalid {name} '{s}'"),
    })
}

fn parse_star_i32(s: &str, default: i32, line: usize, name: &str) -> Result<i32, CodecError> {
    if s == "*" {
        Ok(default)
    } else {
        parse_i32_col(s, line, name)
    }
}

fn parse_star_f64(s: &str, default: f64, line: usize, name: &str) -> Result<f64, CodecError> {
    if s == "*" {
        Ok(default)
    } else {
        s.parse().map_err(|_| CodecError::InvalidChannelTable {
            line,
            reason: format!("invalid {name} '{s}'"),
        })
    }
}

fn parse_opt_f64(s: &str) -> Option<f64> {
    if s == "*" || s == "-" {
        None
    } else {
        s.parse().ok()
    }
}

fn with_line(err: CodecError, line: usize) -> CodecError {
    CodecError::InvalidChannelTable {
        line,
        reason: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ch_with_non_utf8_comment_sibling_inheritance_and_map_precedence() {
        let mut ch_bytes =
            b"5A11 1 0 KTBR U 4 21 175 m/s 0.5 0.62 18 4.1e-6 12.25 47.5 312 0 0 ".to_vec();
        ch_bytes.extend_from_slice(&[0xFF, 0xFE, 0x80, 0xC1]);
        ch_bytes.extend_from_slice(b"\n5A12 1 0 KTBR N 4 21 175 m/s 0.5 0.62 18 4.1e-6\n");
        ch_bytes.extend_from_slice(b"5A14 1 0 KTBR wU 6 23 955 m/s 45 0.68 -9 1.7e-6\n");

        let ch_table = ChannelTable::parse_ch_bytes(&ch_bytes).expect("parse ch");
        assert_eq!(
            ch_table.entries()[1]
                .coordinates
                .expect("inherited")
                .elevation_m,
            312.0
        );

        let map_table =
            ChannelTable::parse_win2sl_map_bytes(b"5A12 JP.KTBR2.01.HHN HHN\n").expect("map");
        let merged = ChannelTable::merge_with_map_precedence(ch_table, map_table);
        let opts = ChannelMappingOptions::default();

        let r_u = merged.resolve(0x5A11, 100.0, None, &opts).expect("u");
        assert_eq!((r_u.network.as_str(), r_u.channel.as_str()), ("XX", "EHZ"));

        let r_n = merged.resolve(0x5A12, 100.0, None, &opts).expect("n");
        assert_eq!(r_n.seed_string(), "JP.KTBR2.01.HHN");
        assert!(r_n.calibration.is_some());

        let r_wu = merged.resolve(0x5A14, 20.0, None, &opts).expect("wu");
        assert_eq!(r_wu.channel, "BHZ");
    }

    #[test]
    fn parses_eri_extra_column_and_temporal_epochs() {
        let data = b"\
1001 1 0 0 STA1 UD 0 0 200 m/s 1 0.7 0 1e-6 35.0 139.0 100 0 0 --start=2020-01-01T00:00:00 --end=2020-12-31T23:59:59
1001 1 0 0 STA1 UD 0 0 250 m/s 1 0.7 0 1e-6 35.0 139.0 100 0 0 --start=2021-01-01T00:00:00
";
        let tbl = ChannelTable::parse_ch_bytes(data).expect("eri");
        let opts = ChannelMappingOptions::default();
        let ts_2020 = WinCalendarTime {
            year: 2020,
            month: 6,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            subsec_ns: 0,
        }
        .to_unix_nanos(TzOffset::UTC)
        .expect("ts");
        let ts_2022 = WinCalendarTime {
            year: 2022,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            subsec_ns: 0,
        }
        .to_unix_nanos(TzOffset::UTC)
        .expect("ts");

        assert_eq!(
            tbl.resolve(0x1001, 100.0, Some(ts_2020), &opts)
                .and_then(|r| r.calibration)
                .map(|c| c.sensitivity),
            Some(200.0)
        );
        assert_eq!(
            tbl.resolve(0x1001, 100.0, Some(ts_2022), &opts)
                .and_then(|r| r.calibration)
                .map(|c| c.sensitivity),
            Some(250.0)
        );
    }

    #[test]
    fn parses_nied_prefix_and_net_map() {
        let data = b"0A01 1 0 N.AAKH U 0 24 200 m/s/s 0 0.7 0 1e-6\n";
        let tbl = ChannelTable::parse_ch_bytes(data).expect("ch");
        let mut opts = ChannelMappingOptions::default();
        opts.net_map.insert("N".to_string(), "JP".to_string());
        let resolved = tbl.resolve(0x0A01, 100.0, None, &opts).expect("resolved");
        assert_eq!(resolved.network, "JP");
        assert_eq!(resolved.station, "AAKH");
        assert_eq!(resolved.channel, "HNZ");
    }

    #[test]
    fn supports_two_col_map_numeric_station_names_warnings_and_orientation_overrides() {
        let map = ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA1..HHZ\n0101 JP.STA1.00.HHE\n")
            .expect("2-col map");
        let opts = ChannelMappingOptions::default();
        let r0 = map.resolve(0x0100, 100.0, None, &opts).expect("0100");
        assert_eq!(r0.seed_string(), "JP.STA1..HHZ");
        assert!(r0.warnings.is_empty());
        let r1 = map.resolve(0x0101, 100.0, None, &opts).expect("0101");
        assert_eq!(r1.seed_string(), "JP.STA1.00.HHE");
        assert_eq!((r1.azimuth_deg, r1.dip_deg), (90.0, 0.0));

        assert!(ChannelTable::parse_win2sl_map_bytes(b"0100 JP.STA1\n").is_err());

        // Numeric station name "0001" in both standard 18-col and ERI extra-column rows.
        let ch = ChannelTable::parse_ch_bytes(
            b"\
0200 1 0 0001 U 4 21 175 m/s 0.5 0.62 18 4.1e-6 12.25 47.5 312 0 0
0201 1 0 9 0001 D 4 21 175 * * 0.62 18 4.1e-6
",
        )
        .expect("numeric station");
        let xx_res = ch.resolve(0x0200, 100.0, None, &opts).expect("0200 xx");
        assert_eq!(xx_res.station, "0001");
        assert_eq!(xx_res.warnings.len(), 1);

        let mut custom_opts = ChannelMappingOptions {
            default_network: "JP".to_string(),
            ..ChannelMappingOptions::default()
        };
        custom_opts
            .comp_map
            .insert("D".to_string(), "HHZ".to_string());
        let jp_res = ch.resolve(0x0201, 100.0, None, &custom_opts).expect("0201");
        assert_eq!(jp_res.station, "0001");
        assert!(jp_res.warnings.is_empty());
        assert_eq!(jp_res.channel, "HHZ");
        assert_eq!((jp_res.azimuth_deg, jp_res.dip_deg), (0.0, 90.0));

        // Explicit channel override on U -> HHN updates azimuth/dip to North.
        let map_override =
            ChannelTable::parse_win2sl_map_bytes(b"0200 JP.0001..HHN\n").expect("map");
        let merged = ChannelTable::merge_with_map_precedence(ch, map_override);
        let ov_res = merged.resolve(0x0200, 100.0, None, &opts).expect("ov");
        assert_eq!(ov_res.channel, "HHN");
        assert_eq!((ov_res.azimuth_deg, ov_res.dip_deg), (0.0, 0.0));
    }
}
