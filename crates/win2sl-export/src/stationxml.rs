use std::collections::{BTreeMap, HashMap};
use std::f64::consts::PI;
use std::fs::File;
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use win2sl_codec::{
    ChannelEntry, ChannelMappingOptions, ChannelTable, DecodeOptions, ResolvedChannel,
    SensorCalibration, SensorUnit, StreamEvent, TzOffset, WinCalendarTime, WinStreamReader,
};

use crate::convert::{collect_win_files_with_options, effective_sample_rate, is_real_io_error};
use crate::error::ExportError;

#[derive(Debug, Clone, PartialEq)]
pub struct StationXmlOptions {
    pub source_name: String,
    pub sender: Option<String>,
    pub default_sample_rate_hz: f64,
    pub inferred_sample_rates: HashMap<u16, f64>,
    pub mapping_options: ChannelMappingOptions,
    pub depth_m: f64,
}

impl Default for StationXmlOptions {
    fn default() -> Self {
        Self {
            source_name: "win2sl".to_string(),
            sender: None,
            default_sample_rate_hz: 100.0,
            inferred_sample_rates: HashMap::new(),
            mapping_options: ChannelMappingOptions::default(),
            depth_m: 0.0,
        }
    }
}

pub fn infer_sample_rates_from_files(
    paths: &[PathBuf],
    decode_options: &DecodeOptions,
) -> Result<HashMap<u16, f64>, ExportError> {
    let files = collect_win_files_with_options(paths, decode_options)?;
    let mut rates = HashMap::new();
    for path in &files {
        let file = File::open(path)?;
        let mut reader = WinStreamReader::new(BufReader::new(file), decode_options.clone());
        loop {
            match reader.next_event() {
                Ok(Some(StreamEvent::SecondBlock(sb))) => {
                    for ch in &sb.channels {
                        let sr = effective_sample_rate(ch);
                        rates.entry(ch.channel_id).or_insert(sr);
                    }
                }
                Ok(Some(StreamEvent::MonitorPacket { .. })) => {}
                Ok(None) => break,
                Err(err) if is_real_io_error(&err) => return Err(ExportError::Codec(err)),
                Err(_) => break,
            }
        }
    }
    Ok(rates)
}

pub fn write_stationxml<W: Write>(
    table: &ChannelTable,
    opts: &StationXmlOptions,
    writer: &mut W,
) -> Result<Vec<String>, ExportError> {
    if !opts.default_sample_rate_hz.is_finite() || opts.default_sample_rate_hz <= 0.0 {
        return Err(ExportError::InvalidConfig(format!(
            "invalid default_sample_rate_hz {}",
            opts.default_sample_rate_hz
        )));
    }
    if !opts.depth_m.is_finite() {
        return Err(ExportError::InvalidConfig(
            "depth_m must be finite".to_string(),
        ));
    }

    let mut warnings = Vec::new();
    if opts.depth_m < 0.0 {
        warnings.push(format!("negative channel depth {} m", opts.depth_m));
    }

    let mut normalized = table.clone();
    normalized.inherit_sibling_coordinates();
    if normalized.entries().is_empty() {
        warnings.push("channel table contains zero entries".to_string());
    }

    let resolved_all = normalized.resolve_all(
        &opts.inferred_sample_rates,
        opts.default_sample_rate_hz,
        &opts.mapping_options,
    );

    type StationGroup<'a> = BTreeMap<String, Vec<ResolvedItem<'a>>>;
    let mut networks: BTreeMap<String, StationGroup<'_>> = BTreeMap::new();

    for (entry, resolved) in normalized.entries().iter().zip(resolved_all) {
        let sr = opts
            .inferred_sample_rates
            .get(&entry.channel_id)
            .copied()
            .unwrap_or(opts.default_sample_rate_hz);
        if !sr.is_finite() || sr <= 0.0 {
            return Err(ExportError::InvalidConfig(format!(
                "invalid sample rate {sr} for channel {:04X}",
                entry.channel_id
            )));
        }

        warnings.extend(resolved.warnings.iter().cloned());
        if resolved.coordinates.is_none() {
            warnings.push(format!(
                "channel {:04X} ({}): missing coordinates; defaulting to 0.0, 0.0, 0.0",
                resolved.channel_id,
                resolved.seed_string()
            ));
        } else if let Some(coords) = resolved.coordinates
            && !(-12_000.0..=8_900.0).contains(&coords.elevation_m)
        {
            warnings.push(format!(
                "channel {:04X} ({}): elevation {} m outside [-12000.0, 8900.0]",
                resolved.channel_id,
                resolved.seed_string(),
                coords.elevation_m
            ));
        }

        if let Some(cal) = &resolved.calibration {
            if cal.unit == SensorUnit::DisplacementM {
                warnings.push(format!(
                    "channel {:04X} ({}): displacement unit 'M' assumes N_z = 2 zeros",
                    resolved.channel_id,
                    resolved.seed_string()
                ));
            }
        } else {
            warnings.push(format!(
                "channel {:04X} ({}): missing calibration; omitting <Response>",
                resolved.channel_id,
                resolved.seed_string()
            ));
        }

        networks
            .entry(resolved.network.clone())
            .or_default()
            .entry(resolved.station.clone())
            .or_default()
            .push(ResolvedItem {
                entry,
                resolved,
                sample_rate_hz: sr,
            });
    }

    for stations in networks.values_mut() {
        for items in stations.values_mut() {
            items.sort_by(|a, b| {
                a.resolved
                    .location
                    .cmp(&b.resolved.location)
                    .then_with(|| a.resolved.channel.cmp(&b.resolved.channel))
                    .then_with(|| a.entry.start_epoch_ns.cmp(&b.entry.start_epoch_ns))
                    .then_with(|| a.resolved.channel_id.cmp(&b.resolved.channel_id))
            });
        }
    }

    writeln!(writer, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
    writeln!(
        writer,
        "<FDSNStationXML xmlns=\"http://www.fdsn.org/xml/station/1\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:schemaLocation=\"http://www.fdsn.org/xml/station/1 https://www.fdsn.org/xml/station/fdsn-station-1.2.xsd\" schemaVersion=\"1.2\">"
    )?;
    writeln!(
        writer,
        "  <Source>{}</Source>",
        xml_escape(&opts.source_name)
    )?;
    if let Some(sender) = opts.sender.as_deref().filter(|s| !s.is_empty()) {
        writeln!(writer, "  <Sender>{}</Sender>", xml_escape(sender))?;
    }
    writeln!(writer, "  <Created>{}</Created>", current_utc_iso())?;

    for (net_code, stations) in &networks {
        writeln!(writer, "  <Network code=\"{}\">", xml_escape(net_code))?;
        for (sta_code, items) in stations {
            let sta_coords = pick_station_coordinates(items);
            writeln!(writer, "    <Station code=\"{}\">", xml_escape(sta_code))?;
            writeln!(
                writer,
                "      <Latitude>{}</Latitude>",
                format_xml_f64(sta_coords.0)
            )?;
            writeln!(
                writer,
                "      <Longitude>{}</Longitude>",
                format_xml_f64(sta_coords.1)
            )?;
            writeln!(
                writer,
                "      <Elevation>{}</Elevation>",
                format_xml_f64(sta_coords.2)
            )?;
            writeln!(writer, "      <Site>")?;
            writeln!(writer, "        <Name>{}</Name>", xml_escape(sta_code))?;
            writeln!(writer, "      </Site>")?;

            for item in items {
                write_channel(writer, item, opts.depth_m)?;
            }

            writeln!(writer, "    </Station>")?;
        }
        writeln!(writer, "  </Network>")?;
    }

    writeln!(writer, "</FDSNStationXML>")?;
    writer.flush()?;
    Ok(warnings)
}

struct ResolvedItem<'a> {
    entry: &'a ChannelEntry,
    resolved: ResolvedChannel,
    sample_rate_hz: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct ResponseParams {
    input_unit: &'static str,
    f_ref: f64,
    a0: f64,
    zeros: Vec<(f64, f64)>,
    poles: Vec<(f64, f64)>,
    stage1_gain: f64,
    stage2_gain: f64,
    total_sensitivity: f64,
}

fn compute_response_params(
    cal: &SensorCalibration,
    sample_rate_hz: f64,
) -> Result<ResponseParams, ExportError> {
    if !cal.adc_v_per_lsb.is_finite() || cal.adc_v_per_lsb <= 0.0 {
        return Err(ExportError::InvalidConfig(format!(
            "invalid adc_v_per_lsb {}: expected finite > 0",
            cal.adc_v_per_lsb
        )));
    }
    if !cal.sensitivity.is_finite()
        || !cal.period_s.is_finite()
        || !cal.damping.is_finite()
        || !cal.preamp_gain_db.is_finite()
    {
        return Err(ExportError::InvalidConfig(
            "non-finite sensor calibration value".to_string(),
        ));
    }

    // Keep f_ref inside sensor passband and below Nyquist (0.4 * sr) per FDSN/SeisComP rules.
    let f_ref = if cal.period_s >= 10.0 || cal.unit == SensorUnit::AccelerationMs2 {
        1.0_f64.min(0.4 * sample_rate_hz)
    } else {
        20.0_f64.min(0.4 * sample_rate_hz)
    };

    let (zeros, poles, a0) = if cal.period_s <= 0.0 || cal.damping <= 0.0 {
        (Vec::new(), Vec::new(), 1.0)
    } else {
        let w0 = 2.0 * PI / cal.period_s;
        let w_ref = 2.0 * PI * f_ref;
        let h = cal.damping;
        let nz = match cal.unit {
            SensorUnit::VelocityMs | SensorUnit::DisplacementM => 2usize,
            SensorUnit::AccelerationMs2 => 0usize,
        };
        let zeros = vec![(0.0, 0.0); nz];
        let poles = if h < 1.0 - 1e-12 {
            let im = w0 * (1.0 - h * h).sqrt();
            vec![(-h * w0, im), (-h * w0, -im)]
        } else if (h - 1.0).abs() <= 1e-12 {
            vec![(-w0, 0.0), (-w0, 0.0)]
        } else {
            let root = (h * h - 1.0).sqrt();
            vec![(-w0 * (h + root), 0.0), (-w0 * (h - root), 0.0)]
        };

        let mag = ((w0 * w0 - w_ref * w_ref).powi(2) + (2.0 * h * w0 * w_ref).powi(2)).sqrt();
        let a0 = if nz == 2 { mag / (w_ref * w_ref) } else { mag };
        (zeros, poles, a0)
    };

    let stage1_gain = cal.sensitivity;
    let stage2_gain = 10.0_f64.powf(cal.preamp_gain_db / 20.0) / cal.adc_v_per_lsb;
    let total_sensitivity = stage1_gain * stage2_gain;

    Ok(ResponseParams {
        input_unit: cal.unit.stationxml_unit(),
        f_ref,
        a0,
        zeros,
        poles,
        stage1_gain,
        stage2_gain,
        total_sensitivity,
    })
}

fn write_channel<W: Write>(
    writer: &mut W,
    item: &ResolvedItem<'_>,
    depth_m: f64,
) -> Result<(), ExportError> {
    let ch = &item.resolved;
    let mut attrs = format!(
        "code=\"{}\" locationCode=\"{}\"",
        xml_escape(&ch.channel),
        xml_escape(&ch.location)
    );
    if let Some(start_ns) = item.entry.start_epoch_ns
        && let Some(iso) = format_epoch_ns(start_ns)
    {
        attrs.push_str(&format!(" startDate=\"{iso}\""));
    }
    if let Some(end_ns) = item.entry.end_epoch_ns
        && let Some(iso) = format_epoch_ns(end_ns)
    {
        attrs.push_str(&format!(" endDate=\"{iso}\""));
    }

    let (lat, lon, elev) = ch.coordinates.map_or((0.0, 0.0, 0.0), |c| {
        (c.latitude, c.longitude, c.elevation_m)
    });

    writeln!(writer, "      <Channel {attrs}>")?;
    writeln!(
        writer,
        "        <Latitude>{}</Latitude>",
        format_xml_f64(lat)
    )?;
    writeln!(
        writer,
        "        <Longitude>{}</Longitude>",
        format_xml_f64(lon)
    )?;
    writeln!(
        writer,
        "        <Elevation>{}</Elevation>",
        format_xml_f64(elev)
    )?;
    writeln!(writer, "        <Depth>{}</Depth>", format_xml_f64(depth_m))?;
    writeln!(
        writer,
        "        <Azimuth>{}</Azimuth>",
        format_xml_f64(ch.azimuth_deg)
    )?;
    writeln!(writer, "        <Dip>{}</Dip>", format_xml_f64(ch.dip_deg))?;
    writeln!(
        writer,
        "        <SampleRate>{}</SampleRate>",
        format_xml_f64(item.sample_rate_hz)
    )?;

    if let Some(cal) = &ch.calibration {
        let resp = compute_response_params(cal, item.sample_rate_hz)?;
        write_response(writer, &resp, item.sample_rate_hz)?;
    }

    writeln!(writer, "      </Channel>")?;
    Ok(())
}

fn write_response<W: Write>(
    writer: &mut W,
    resp: &ResponseParams,
    sample_rate_hz: f64,
) -> Result<(), ExportError> {
    let f_ref_str = format_xml_f64(resp.f_ref);
    writeln!(writer, "        <Response>")?;
    writeln!(writer, "          <InstrumentSensitivity>")?;
    writeln!(
        writer,
        "            <Value>{}</Value>",
        format_xml_f64(resp.total_sensitivity)
    )?;
    writeln!(writer, "            <Frequency>{f_ref_str}</Frequency>")?;
    writeln!(writer, "            <InputUnits>")?;
    writeln!(writer, "              <Name>{}</Name>", resp.input_unit)?;
    writeln!(writer, "            </InputUnits>")?;
    writeln!(writer, "            <OutputUnits>")?;
    writeln!(writer, "              <Name>COUNTS</Name>")?;
    writeln!(writer, "            </OutputUnits>")?;
    writeln!(writer, "          </InstrumentSensitivity>")?;

    writeln!(writer, "          <Stage number=\"1\">")?;
    writeln!(writer, "            <PolesZeros>")?;
    writeln!(writer, "              <InputUnits>")?;
    writeln!(writer, "                <Name>{}</Name>", resp.input_unit)?;
    writeln!(writer, "              </InputUnits>")?;
    writeln!(writer, "              <OutputUnits>")?;
    writeln!(writer, "                <Name>V</Name>")?;
    writeln!(writer, "              </OutputUnits>")?;
    writeln!(
        writer,
        "              <PzTransferFunctionType>LAPLACE (RADIANS/SECOND)</PzTransferFunctionType>"
    )?;
    writeln!(
        writer,
        "              <NormalizationFactor>{}</NormalizationFactor>",
        format_xml_f64(resp.a0)
    )?;
    writeln!(
        writer,
        "              <NormalizationFrequency>{f_ref_str}</NormalizationFrequency>"
    )?;
    for (idx, (re, im)) in resp.zeros.iter().enumerate() {
        writeln!(writer, "              <Zero number=\"{idx}\">")?;
        writeln!(
            writer,
            "                <Real>{}</Real>",
            format_xml_f64(*re)
        )?;
        writeln!(
            writer,
            "                <Imaginary>{}</Imaginary>",
            format_xml_f64(*im)
        )?;
        writeln!(writer, "              </Zero>")?;
    }
    for (idx, (re, im)) in resp.poles.iter().enumerate() {
        writeln!(writer, "              <Pole number=\"{idx}\">")?;
        writeln!(
            writer,
            "                <Real>{}</Real>",
            format_xml_f64(*re)
        )?;
        writeln!(
            writer,
            "                <Imaginary>{}</Imaginary>",
            format_xml_f64(*im)
        )?;
        writeln!(writer, "              </Pole>")?;
    }
    writeln!(writer, "            </PolesZeros>")?;
    writeln!(writer, "            <StageGain>")?;
    writeln!(
        writer,
        "              <Value>{}</Value>",
        format_xml_f64(resp.stage1_gain)
    )?;
    writeln!(writer, "              <Frequency>{f_ref_str}</Frequency>")?;
    writeln!(writer, "            </StageGain>")?;
    writeln!(writer, "          </Stage>")?;

    // Fold preamp dB gain into Stage 2 DIGITAL ADC so SeisComP avoids spurious analogueFilterChain PAZ entries.
    writeln!(writer, "          <Stage number=\"2\">")?;
    writeln!(writer, "            <Coefficients>")?;
    writeln!(writer, "              <InputUnits>")?;
    writeln!(writer, "                <Name>V</Name>")?;
    writeln!(writer, "              </InputUnits>")?;
    writeln!(writer, "              <OutputUnits>")?;
    writeln!(writer, "                <Name>COUNTS</Name>")?;
    writeln!(writer, "              </OutputUnits>")?;
    writeln!(
        writer,
        "              <CfTransferFunctionType>DIGITAL</CfTransferFunctionType>"
    )?;
    writeln!(writer, "            </Coefficients>")?;
    writeln!(writer, "            <Decimation>")?;
    writeln!(
        writer,
        "              <InputSampleRate>{}</InputSampleRate>",
        format_xml_f64(sample_rate_hz)
    )?;
    writeln!(writer, "              <Factor>1</Factor>")?;
    writeln!(writer, "              <Offset>0</Offset>")?;
    writeln!(writer, "              <Delay>0.0</Delay>")?;
    writeln!(writer, "              <Correction>0.0</Correction>")?;
    writeln!(writer, "            </Decimation>")?;
    writeln!(writer, "            <StageGain>")?;
    writeln!(
        writer,
        "              <Value>{}</Value>",
        format_xml_f64(resp.stage2_gain)
    )?;
    writeln!(writer, "              <Frequency>0.0</Frequency>")?;
    writeln!(writer, "            </StageGain>")?;
    writeln!(writer, "          </Stage>")?;
    writeln!(writer, "        </Response>")?;
    Ok(())
}

fn pick_station_coordinates(items: &[ResolvedItem<'_>]) -> (f64, f64, f64) {
    if let Some(vertical) = items
        .iter()
        .find(|it| it.resolved.coordinates.is_some() && it.resolved.dip_deg.abs() == 90.0)
        && let Some(c) = vertical.resolved.coordinates
    {
        return (c.latitude, c.longitude, c.elevation_m);
    }
    if let Some(first) = items.iter().find_map(|it| it.resolved.coordinates) {
        return (first.latitude, first.longitude, first.elevation_m);
    }
    (0.0, 0.0, 0.0)
}

fn format_xml_f64(val: f64) -> String {
    if val == 0.0 {
        return "0.0".to_string();
    }
    if val.fract() == 0.0 && val.abs() < 1e15 {
        format!("{val:.1}")
    } else {
        format!("{val}")
    }
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn format_epoch_ns(unix_ns: i64) -> Option<String> {
    let cal = WinCalendarTime::from_unix_nanos(unix_ns, TzOffset::UTC).ok()?;
    Some(format!("{cal}Z"))
}

fn current_utc_iso() -> String {
    let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return "1970-01-01T00:00:00Z".to_string();
    };
    let Ok(secs) = i64::try_from(dur.as_secs()) else {
        return "1970-01-01T00:00:00Z".to_string();
    };
    let Ok(cal) =
        WinCalendarTime::from_unix_nanos(secs.saturating_mul(1_000_000_000), TzOffset::UTC)
    else {
        return "1970-01-01T00:00:00Z".to_string();
    };
    format!("{cal}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use win2sl_codec::{
        ChannelBlock, SampleSizeCode, SecondBlock, WinFormat, encode_win1_file_block,
    };

    fn eval_pz_mag(a0: f64, zeros: &[(f64, f64)], poles: &[(f64, f64)], freq_hz: f64) -> f64 {
        let w = 2.0 * PI * freq_hz;
        let mut num = 1.0f64;
        for &(zr, zi) in zeros {
            let dr = -zr;
            let di = w - zi;
            num *= (dr * dr + di * di).sqrt();
        }
        let mut den = 1.0f64;
        for &(pr, pi) in poles {
            let dr = -pr;
            let di = w - pi;
            den *= (dr * dr + di * di).sqrt();
        }
        a0 * num / den
    }

    #[test]
    fn generates_two_stage_stationxml_with_sibling_coords_and_negative_gain() {
        let ch_data = b"\
5A11 1 0 N.KTBR U 4 21 175 m/s 0.5 0.62 18 4.1e-6 12.25 47.5 312 0 0
5A12 1 0 N.KTBR N 4 21 175 m/s 0.5 0.62 18 4.1e-6
5A14 1 0 N.KTBR wU 6 23 955 m/s 45 0.68 -9 1.7e-6 12.25 47.5 312 0 0
";
        let table = ChannelTable::parse_ch_bytes(ch_data).expect("parse ch");
        let mut opts = StationXmlOptions::default();
        opts.mapping_options
            .net_map
            .insert("N".to_string(), "JP".to_string());
        opts.inferred_sample_rates.insert(0x5A11, 100.0);
        opts.inferred_sample_rates.insert(0x5A12, 100.0);
        opts.inferred_sample_rates.insert(0x5A14, 20.0);
        opts.sender = Some("Obs<Test>&Co".to_string());

        let mut buf = Vec::new();
        let warnings = write_stationxml(&table, &opts, &mut buf).expect("write stationxml");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        let xml = String::from_utf8(buf).expect("utf8");
        assert!(xml.contains("xmlns=\"http://www.fdsn.org/xml/station/1\""));
        assert!(xml.contains("schemaVersion=\"1.2\""));
        assert!(xml.contains("<Source>win2sl</Source>"));
        assert!(xml.contains("<Sender>Obs&lt;Test&gt;&amp;Co</Sender>"));
        assert!(xml.contains("<Network code=\"JP\">"));
        assert!(xml.contains("<Station code=\"KTBR\">"));
        assert!(xml.contains("<Channel code=\"EHN\" locationCode=\"\">"));
        assert!(xml.contains("<Depth>0.0</Depth>"));
        assert!(xml.contains("<InputUnits>\n              <Name>M/S</Name>"));
        assert!(xml.contains("<OutputUnits>\n              <Name>COUNTS</Name>"));
        assert!(xml.contains("<OutputUnits>\n                <Name>V</Name>"));
        assert!(xml.contains("<CfTransferFunctionType>DIGITAL</CfTransferFunctionType>"));
        assert!(!xml.contains("m/s/s"));
        assert!(!xml.contains("<Stage number=\"3\">"));

        // Sibling EHN inherited elevation 312.0 from U.
        assert_eq!(xml.matches("<Elevation>312.0</Elevation>").count(), 4);

        // Verify f_ref alignment across NormalizationFrequency, Stage 1 StageGain, and InstrumentSensitivity.
        assert!(xml.contains("<NormalizationFrequency>20.0</NormalizationFrequency>"));
        assert!(xml.contains("<NormalizationFrequency>1.0</NormalizationFrequency>"));
        assert!(xml.contains("<Frequency>20.0</Frequency>"));
        assert!(xml.contains("<Frequency>1.0</Frequency>"));

        // Verify -9 dB preamp gain folded into Stage 2.
        let expected_neg_stage2 = 10.0_f64.powf(-9.0 / 20.0) / 1.7e-6;
        assert!(xml.contains(&format!(
            "<Value>{}</Value>",
            format_xml_f64(expected_neg_stage2)
        )));
        let expected_total = 955.0 * expected_neg_stage2;
        assert!(xml.contains(&format!(
            "<Value>{}</Value>",
            format_xml_f64(expected_total)
        )));
    }

    #[test]
    fn response_math_covers_accel_disp_damping_regimes_and_flat() {
        // Underdamped velocity sensor (h = 0.7).
        let vel = SensorCalibration {
            sensitivity: 200.0,
            unit: SensorUnit::VelocityMs,
            period_s: 1.0,
            damping: 0.7,
            preamp_gain_db: 0.0,
            adc_v_per_lsb: 1e-6,
            p_corr_s: 0.0,
            s_corr_s: 0.0,
        };
        let r_vel = compute_response_params(&vel, 100.0).expect("vel");
        assert_eq!(r_vel.input_unit, "M/S");
        assert_eq!(r_vel.f_ref, 20.0);
        assert_eq!(r_vel.zeros.len(), 2);
        assert_eq!(r_vel.poles.len(), 2);
        assert!(
            (eval_pz_mag(r_vel.a0, &r_vel.zeros, &r_vel.poles, r_vel.f_ref) - 1.0).abs() < 1e-12
        );

        // Critically damped (h = 1.0) accelerometer (0 zeros, f_ref = 1.0 Hz, M/S**2).
        let acc_crit = SensorCalibration {
            sensitivity: 10.0,
            unit: SensorUnit::AccelerationMs2,
            period_s: 0.02,
            damping: 1.0,
            preamp_gain_db: 0.0,
            adc_v_per_lsb: 1e-6,
            p_corr_s: 0.0,
            s_corr_s: 0.0,
        };
        let r_acc = compute_response_params(&acc_crit, 100.0).expect("acc");
        assert_eq!(r_acc.input_unit, "M/S**2");
        assert_eq!(r_acc.f_ref, 1.0);
        assert_eq!(r_acc.zeros.len(), 0);
        assert_eq!(r_acc.poles.len(), 2);
        assert_eq!(r_acc.poles[0], r_acc.poles[1]);
        assert!((r_acc.poles[0].1).abs() < 1e-12);
        assert!(
            (eval_pz_mag(r_acc.a0, &r_acc.zeros, &r_acc.poles, r_acc.f_ref) - 1.0).abs() < 1e-12
        );

        // Overdamped (h = 2.0) sensor: two distinct negative real poles.
        let over = SensorCalibration {
            damping: 2.0,
            ..vel.clone()
        };
        let r_over = compute_response_params(&over, 20.0).expect("over");
        assert_eq!(r_over.f_ref, 8.0); // min(20.0, 0.4 * 20.0)
        assert_eq!(r_over.poles.len(), 2);
        assert_ne!(r_over.poles[0].0, r_over.poles[1].0);
        assert!(r_over.poles[0].0 < 0.0 && r_over.poles[1].0 < 0.0);
        assert_eq!(r_over.poles[0].1, 0.0);
        assert_eq!(r_over.poles[1].1, 0.0);
        assert!(
            (eval_pz_mag(r_over.a0, &r_over.zeros, &r_over.poles, r_over.f_ref) - 1.0).abs()
                < 1e-12
        );

        // Flat / degenerate (T0 = 0): 0p/0z, A0 = 1.0.
        let flat = SensorCalibration {
            period_s: 0.0,
            ..acc_crit
        };
        let r_flat = compute_response_params(&flat, 100.0).expect("flat");
        assert!(r_flat.zeros.is_empty());
        assert!(r_flat.poles.is_empty());
        assert_eq!(r_flat.a0, 1.0);

        // Displacement unit emits M and warning, plus out-of-bounds elevation warning.
        let disp_ch = b"0300 1 0 STA1 U 0 24 50 m 1 0.7 0 1e-6 35.0 139.0 9500 0 0\n";
        let tbl = ChannelTable::parse_ch_bytes(disp_ch).expect("disp");
        let mut out = Vec::new();
        let warns = write_stationxml(&tbl, &StationXmlOptions::default(), &mut out).expect("xml");
        let xml = String::from_utf8(out).expect("utf8");
        assert!(xml.contains("<Name>M</Name>"));
        assert!(!xml.contains("M/S/S"));
        assert!(warns.iter().any(|w| w.contains("N_z = 2")));
        assert!(warns.iter().any(|w| w.contains("elevation")));
    }

    #[test]
    fn infers_sample_rates_from_win_files() {
        let dir = tempdir().expect("tempdir");
        let sb = SecondBlock {
            format: WinFormat::Win1,
            time: WinCalendarTime {
                year: 2025,
                month: 5,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                subsec_ns: 0,
            },
            raw_byte7: 0,
            raw_bytes8_11: [0; 4],
            channels: vec![
                ChannelBlock {
                    channel_id: 0x0100,
                    sample_size: SampleSizeCode::OneByte,
                    sample_rate: 200,
                    org_id: None,
                    net_id: None,
                    samples: vec![0; 200],
                    minute_packed: false,
                },
                ChannelBlock {
                    channel_id: 0x0101,
                    sample_size: SampleSizeCode::OneByte,
                    sample_rate: 60,
                    org_id: None,
                    net_id: None,
                    samples: vec![0; 60],
                    minute_packed: false,
                },
            ],
        };
        let path = dir.path().join("test.cnt");
        fs::write(&path, encode_win1_file_block(&sb).expect("enc")).expect("write");

        let mut decode_opts = DecodeOptions::default();
        decode_opts.minute_packed_channels.insert(0x0101);
        let rates = infer_sample_rates_from_files(&[path], &decode_opts).expect("infer");
        assert_eq!(rates.get(&0x0100), Some(&200.0));
        assert_eq!(rates.get(&0x0101), Some(&1.0));
    }
}
