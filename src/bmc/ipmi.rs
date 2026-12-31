//! Read-only IPMI fallback for BMCs whose Redfish service has no usable PSU power.
//!
//! The ASRockRack 1U10E BMC publishes an empty Redfish `PowerSupplies` list and placeholder
//! sensor readings, while its IPMI sensors carry the real PSU input power. Only three commands
//! are ever sent besides session setup/teardown: Reserve SDR Repository, Get SDR and Get Sensor
//! Reading, all in a session requested at User privilege.
use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

const PORT: u16 = 623;
const PACKET_TIMEOUT: Duration = Duration::from_secs(2);
const PACKET_ATTEMPTS: u32 = 2;
/// Checked before every command, so one round may overrun by a single command.
const ROUND_BUDGET: Duration = Duration::from_secs(25);
const MAX_SDR_RECORDS: usize = 512;

const NETFN_SENSOR: u8 = 0x04;
const NETFN_STORAGE: u8 = 0x0a;
const CMD_GET_SENSOR_READING: u8 = 0x2d;
const CMD_RESERVE_SDR: u8 = 0x22;
const CMD_GET_SDR: u8 = 0x23;

const LAST_RECORD: u16 = 0xffff;
const FULL_SENSOR_RECORD: u8 = 0x01;
const BMC_OWNER: u8 = 0x20;
const UNIT_WATTS: u8 = 6;
/// Offsets inside a Full Sensor Record, counted from the record header.
const HEADER_LEN: u8 = 5;
const BODY_OFFSET: u8 = 5;
const FACTORS_OFFSET: u8 = 20;
const NAME_OFFSET: u8 = 47;
const MAX_NAME: u8 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Session,
    Command,
    Completion(u8),
    Malformed,
    Budget,
    MissingSensor,
    UnsupportedSensor,
    Unavailable,
}

impl Error {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Command => "command",
            Self::Completion(_) => "completion_code",
            Self::Malformed => "malformed_response",
            Self::Budget => "round_budget",
            Self::MissingSensor => "sensor_not_found",
            Self::UnsupportedSensor => "unsupported_sensor",
            Self::Unavailable => "reading_unavailable",
        }
    }
}

/// One request/response exchange; returns the payload after the completion code.
trait Exchange {
    fn call(&mut self, netfn: u8, cmd: u8, data: &[u8]) -> Result<Vec<u8>, Error>;
}

struct Session {
    client: ipmi::BlockingClient,
    deadline: Instant,
}

impl Exchange for Session {
    fn call(&mut self, netfn: u8, cmd: u8, data: &[u8]) -> Result<Vec<u8>, Error> {
        if Instant::now() >= self.deadline {
            return Err(Error::Budget);
        }
        let response = self
            .client
            .send_raw(netfn, cmd, data)
            .map_err(|_| Error::Command)?;
        match response.completion_code {
            0 => Ok(response.data),
            code => Err(Error::Completion(code)),
        }
    }
}

/// SDR record IDs of the wanted sensors, in the caller's order. Only a lookup hint: name, owner,
/// unit and factors are re-read every round, so a BMC firmware change cannot redirect a reading.
pub type Records = Vec<u16>;

/// Sums the named PSU input sensors. Blocking: call it from `spawn_blocking`.
/// Any missing, disabled or unparsable sensor fails the round; there is never a partial sum.
pub fn input_power(
    address: IpAddr,
    username: &str,
    password: &str,
    names: &[&str],
    records: &mut Option<Records>,
) -> Result<f64, Error> {
    let deadline = Instant::now() + ROUND_BUDGET;
    let client = ipmi::BlockingClient::builder(SocketAddr::new(address, PORT))
        .username(username)
        .password(password)
        .privilege_level(ipmi::PrivilegeLevel::User)
        .timeout(PACKET_TIMEOUT)
        .retries(PACKET_ATTEMPTS)
        .build()
        .map_err(|_| Error::Session)?;
    let mut session = Session { client, deadline };
    let result = sum_sensors(&mut session, names, records);
    // Always release the BMC's session slot, also after a failed round.
    let _ = session.client.close_session();
    result
}

fn sum_sensors(
    bmc: &mut impl Exchange,
    names: &[&str],
    records: &mut Option<Records>,
) -> Result<f64, Error> {
    let reservation = reserve(bmc)?;
    if let Some(known) = records.take().filter(|known| known.len() == names.len()) {
        match read_all(bmc, reservation, names, &known) {
            // The repository changed since the last walk: look the names up again below.
            Err(Error::MissingSensor | Error::Completion(_) | Error::Malformed) => {}
            result => {
                *records = Some(known);
                return result;
            }
        }
    }
    let found = find(bmc, reservation, names)?;
    let result = read_all(bmc, reservation, names, &found);
    *records = Some(found);
    result
}

fn reserve(bmc: &mut impl Exchange) -> Result<[u8; 2], Error> {
    let data = bmc.call(NETFN_STORAGE, CMD_RESERVE_SDR, &[])?;
    data.get(..2)
        .and_then(|id| id.try_into().ok())
        .ok_or(Error::Malformed)
}

/// Returns the next record ID and exactly `count` record bytes.
fn read_sdr(
    bmc: &mut impl Exchange,
    reservation: [u8; 2],
    record: u16,
    offset: u8,
    count: u8,
) -> Result<(u16, Vec<u8>), Error> {
    let [low, high] = record.to_le_bytes();
    let request = [reservation[0], reservation[1], low, high, offset, count];
    let mut data = bmc.call(NETFN_STORAGE, CMD_GET_SDR, &request)?;
    if data.len() != 2 + usize::from(count) {
        return Err(Error::Malformed);
    }
    let body = data.split_off(2);
    Ok((u16::from_le_bytes([data[0], data[1]]), body))
}

/// Reads the sensor name, or `None` for a record that is not a Full Sensor Record.
fn read_name(
    bmc: &mut impl Exchange,
    reservation: [u8; 2],
    record: u16,
) -> Result<(u16, Option<String>), Error> {
    let (next, header) = read_sdr(bmc, reservation, record, 0, HEADER_LEN)?;
    let total = HEADER_LEN.saturating_add(header[4]);
    if header[3] != FULL_SENSOR_RECORD || total <= NAME_OFFSET + 1 {
        return Ok((next, None));
    }
    let count = (total - NAME_OFFSET).min(1 + MAX_NAME);
    let (_, raw) = read_sdr(bmc, reservation, record, NAME_OFFSET, count)?;
    // Type/length byte: bits 7:6 = 3 means 8-bit ASCII, bits 4:0 are the length.
    let length = usize::from(raw[0] & 0x1f);
    let name = (raw[0] >> 6 == 3)
        .then(|| raw.get(1..1 + length))
        .flatten()
        .and_then(|name| std::str::from_utf8(name).ok())
        .map(|name| name.trim_end_matches(['\0', ' ']).to_owned());
    Ok((next, name))
}

fn find(bmc: &mut impl Exchange, reservation: [u8; 2], names: &[&str]) -> Result<Records, Error> {
    let mut found = vec![None; names.len()];
    let mut record = 0;
    for _ in 0..MAX_SDR_RECORDS {
        let (next, name) = read_name(bmc, reservation, record)?;
        if let Some(slot) = name.and_then(|name| names.iter().position(|wanted| *wanted == name)) {
            if found[slot].replace(record).is_some() {
                return Err(Error::UnsupportedSensor);
            }
        }
        if next == LAST_RECORD {
            break;
        }
        record = next;
    }
    found
        .into_iter()
        .collect::<Option<_>>()
        .ok_or(Error::MissingSensor)
}

fn read_all(
    bmc: &mut impl Exchange,
    reservation: [u8; 2],
    names: &[&str],
    records: &[u16],
) -> Result<f64, Error> {
    let mut total = 0.;
    for (wanted, record) in names.iter().zip(records) {
        if read_name(bmc, reservation, *record)?.1.as_deref() != Some(*wanted) {
            return Err(Error::MissingSensor);
        }
        let (_, key) = read_sdr(bmc, reservation, *record, BODY_OFFSET, 3)?;
        let (_, factors) = read_sdr(bmc, reservation, *record, FACTORS_OFFSET, 10)?;
        // The client always addresses LUN 0 of the BMC itself.
        if key[0] != BMC_OWNER || key[1] & 0x03 != 0 {
            return Err(Error::UnsupportedSensor);
        }
        let scale = Scale::parse(&factors)?;
        let reading = bmc.call(NETFN_SENSOR, CMD_GET_SENSOR_READING, &[key[2]])?;
        let [raw, flags, ..] = reading[..] else {
            return Err(Error::Malformed);
        };
        // Bit 6: scanning enabled. Bit 5: reading unavailable.
        if flags & 0x40 == 0 || flags & 0x20 != 0 {
            return Err(Error::Unavailable);
        }
        let watts = scale.apply(raw);
        if !watts.is_finite() || watts < 0. {
            return Err(Error::Malformed);
        }
        total += watts;
    }
    Ok(total)
}

/// `y = (M * raw + B * 10^b_exp) * 10^r_exp`, for linear unsigned watt sensors only.
struct Scale {
    m: i32,
    b: i32,
    b_exp: i32,
    r_exp: i32,
}

impl Scale {
    /// `bytes` are record offsets 20..30: units (3), linearization, M (2), B (2), accuracy, exponents.
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let &[units, base, modifier, linearization, m_low, m_high, b_low, b_high, _, exponents] =
            bytes
        else {
            return Err(Error::Malformed);
        };
        // units == 0: unsigned analog reading, no rate, no modifier, not a percentage.
        if units != 0 || base != UNIT_WATTS || modifier != 0 || linearization & 0x7f != 0 {
            return Err(Error::UnsupportedSensor);
        }
        let ten_bits = |low, high| signed(i32::from(low) | i32::from(high & 0xc0) << 2, 10);
        let m = ten_bits(m_low, m_high);
        if m == 0 {
            return Err(Error::UnsupportedSensor);
        }
        Ok(Self {
            m,
            b: ten_bits(b_low, b_high),
            b_exp: signed(i32::from(exponents & 0x0f), 4),
            r_exp: signed(i32::from(exponents >> 4), 4),
        })
    }

    fn apply(&self, raw: u8) -> f64 {
        let offset = f64::from(self.b) * 10f64.powi(self.b_exp);
        (f64::from(self.m) * f64::from(raw) + offset) * 10f64.powi(self.r_exp)
    }
}

fn signed(value: i32, bits: u32) -> i32 {
    if value >= 1 << (bits - 1) {
        value - (1 << bits)
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 2] = ["PWR_PSU1_PIN", "PWR_PSU2_PIN"];

    /// In-memory BMC: (record ID, record bytes) in repository order plus readings by number.
    struct Fake {
        records: Vec<(u16, Vec<u8>)>,
        readings: Vec<(u8, [u8; 2])>,
        calls: Vec<(u8, u8)>,
    }

    impl Exchange for Fake {
        fn call(&mut self, netfn: u8, cmd: u8, data: &[u8]) -> Result<Vec<u8>, Error> {
            self.calls.push((netfn, cmd));
            match (netfn, cmd) {
                (NETFN_STORAGE, CMD_RESERVE_SDR) => Ok(vec![7, 0]),
                (NETFN_STORAGE, CMD_GET_SDR) => {
                    assert_eq!(data[..2], [7, 0]);
                    let id = u16::from_le_bytes([data[2], data[3]]);
                    let index = match id {
                        0 => 0,
                        id => self
                            .records
                            .iter()
                            .position(|(known, _)| *known == id)
                            .ok_or(Error::Completion(0xcb))?,
                    };
                    let next = self.records.get(index + 1).map_or(LAST_RECORD, |r| r.0);
                    let (start, end) = (usize::from(data[4]), usize::from(data[4] + data[5]));
                    let mut reply = next.to_le_bytes().to_vec();
                    let record = &self.records[index].1;
                    reply.extend(record.get(start..end).ok_or(Error::Completion(0xc9))?);
                    Ok(reply)
                }
                (NETFN_SENSOR, CMD_GET_SENSOR_READING) => self
                    .readings
                    .iter()
                    .find(|(number, _)| *number == data[0])
                    .map(|(_, reading)| reading.to_vec())
                    .ok_or(Error::Completion(0xcb)),
                other => panic!("unexpected command {other:?}"),
            }
        }
    }

    /// Watt sensor with M = 8, like the 1U10E PSU inputs.
    fn sensor(number: u8, name: &str) -> Vec<u8> {
        let mut record = vec![0; 48];
        record[3] = FULL_SENSOR_RECORD;
        record[5] = BMC_OWNER;
        record[7] = number;
        record[21] = UNIT_WATTS;
        record[24] = 8;
        record[47] = 0xc0 | name.len() as u8;
        record.extend(name.bytes());
        record[4] = record.len() as u8 - HEADER_LEN;
        record
    }

    fn bmc() -> Fake {
        Fake {
            records: vec![
                (1, vec![1, 0, 0x51, 0x12, 1, 0]), // not a Full Sensor Record
                (4, sensor(30, "PWR_PSU1_POUT")),
                (5, sensor(118, NAMES[0])),
                (6, sensor(119, NAMES[1])),
            ],
            readings: vec![(30, [99, 0x40]), (118, [14, 0xc0]), (119, [17, 0xc0])],
            calls: vec![],
        }
    }

    #[test]
    fn sums_both_inputs_and_reuses_the_lookup() {
        let mut fake = bmc();
        let mut records = None;
        assert_eq!(sum_sensors(&mut fake, &NAMES, &mut records), Ok(248.));
        assert_eq!(records, Some(vec![5, 6]));
        let first = fake.calls.len();
        assert_eq!(sum_sensors(&mut fake, &NAMES, &mut records), Ok(248.));
        assert!(fake.calls.len() - first < first);
    }

    #[test]
    fn a_moved_sensor_is_looked_up_again_and_never_misread() {
        let mut fake = bmc();
        // The cached IDs now belong to other sensors, or to nothing at all.
        for stale in [vec![4, 5], vec![5, 9]] {
            let mut records = Some(stale);
            assert_eq!(sum_sensors(&mut fake, &NAMES, &mut records), Ok(248.));
            assert_eq!(records, Some(vec![5, 6]));
        }
    }

    #[test]
    fn missing_or_unavailable_psu_never_gives_a_partial_sum() {
        let mut fake = bmc();
        fake.records.pop();
        let result = sum_sensors(&mut fake, &NAMES, &mut None);
        assert_eq!(result, Err(Error::MissingSensor));
        for flags in [0xe0, 0x00, 0x80] {
            let mut fake = bmc();
            fake.readings[2].1[1] = flags;
            let result = sum_sensors(&mut fake, &NAMES, &mut None);
            assert_eq!(result, Err(Error::Unavailable));
        }
    }

    #[test]
    fn duplicate_names_and_foreign_or_non_watt_sensors_are_rejected() {
        let mut fake = bmc();
        fake.records.push((7, sensor(120, NAMES[1])));
        assert_eq!(
            sum_sensors(&mut fake, &NAMES, &mut None),
            Err(Error::UnsupportedSensor)
        );
        // Owner, LUN, signed format, unit, linearization, zero M.
        for (offset, value) in [(5, 0x2c), (6, 1), (20, 0x80), (21, 4), (23, 7), (24, 0)] {
            let mut fake = bmc();
            fake.records[3].1[offset] = value;
            assert_eq!(
                sum_sensors(&mut fake, &NAMES, &mut None),
                Err(Error::UnsupportedSensor),
                "offset {offset}"
            );
        }
    }

    #[test]
    fn truncated_replies_are_malformed() {
        struct Short;
        impl Exchange for Short {
            fn call(&mut self, _: u8, cmd: u8, _: &[u8]) -> Result<Vec<u8>, Error> {
                Ok(vec![0; if cmd == CMD_RESERVE_SDR { 2 } else { 4 }])
            }
        }
        assert_eq!(
            sum_sensors(&mut Short, &NAMES, &mut None),
            Err(Error::Malformed)
        );
    }

    #[test]
    fn scale_handles_ten_bit_and_negative_factors() {
        // M = 260, B = -2, B exponent 1, result exponent -1.
        let scale = Scale::parse(&[0, 6, 0, 0, 4, 0x40, 0xfe, 0xc0, 0, 0xf1]).unwrap();
        assert!((scale.apply(10) - 258.).abs() < 1e-9);
    }
}
