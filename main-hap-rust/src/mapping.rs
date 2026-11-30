use crate::{Error, layout::Role};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub enum Field {
    Power,
    CurrentClimate,
    TargetClimate,
    Ambient,
    Setpoint,
    Swing,
    AcFan,
    Preset(&'static str),
    Display,
    ComfortableWind,
    PurifierPower,
    CurrentPurifier,
    TargetPurifier,
    PurifierFan,
    AirQuality,
    Particles,
    FilterAlarm,
    FilterLife,
    Temperature,
    Humidity,
    Exit,
}

pub enum Action {
    Purifier(String),
    Aircon(Value),
    Exit(bool),
}

impl Field {
    pub fn from_graph(
        role: Role,
        service: &str,
        kind: &str,
        subtype: Option<&str>,
    ) -> Option<Self> {
        use Field::*;
        Some(match (role, service, kind, subtype) {
            (Role::Aircon, "BC" | "B7", "B0", _) => Power,
            (Role::Aircon, "BC", "B1", _) => CurrentClimate,
            (Role::Aircon, "BC", "B2", _) => TargetClimate,
            (Role::Aircon, "BC", "11", _) => Ambient,
            (Role::Aircon, "BC", "D" | "12", _) => Setpoint,
            (Role::Aircon, "BC", "B6", _) => Swing,
            (Role::Aircon, "B7", "29", _) => AcFan,
            (Role::Aircon, "49", "25", Some("display")) => Display,
            (Role::Aircon, "49", "25", Some("comfwind")) => ComfortableWind,
            (Role::Aircon, "49", "25", Some("sleep")) => Preset("sleep"),
            (Role::Aircon, "49", "25", Some("health")) => Preset("health"),
            (Role::Aircon, "49", "25", Some("eco")) => Preset("mildew"),
            (Role::Aircon, "49", "25", Some("clean")) => Preset("clean"),
            (Role::Purifier, "BB", "B0", _) => PurifierPower,
            (Role::Purifier, "BB", "A9", _) => CurrentPurifier,
            (Role::Purifier, "BB", "A8", _) => TargetPurifier,
            (Role::Purifier, "BB", "29", _) => PurifierFan,
            (Role::Purifier, "8D", "95", _) => AirQuality,
            (Role::Purifier, "8D", "C6", _) => Particles,
            (Role::Purifier, "BA", "AC", _) => FilterAlarm,
            (Role::Purifier, "BA", "AB", _) => FilterLife,
            (Role::Purifier, "8A", "11", _) => Temperature,
            (Role::Purifier, "82", "10", _) => Humidity,
            (Role::Exit, "49", "25", _) => Exit,
            _ => return None,
        })
    }

    pub fn readable(self, status: &Value) -> Result<Value, Error> {
        use Field::*;
        let flag = |key: &str| boolean(&status[key]);
        let int = |key: &str| integer(&status[key], u64::MAX);
        let num = |key: &str| {
            status
                .get(key)
                .filter(|value| value.is_number())
                .cloned()
                .ok_or("missing device state")
        };
        Ok(match self {
            Power | PurifierPower => json!(u8::from(flag("power")?)),
            CurrentClimate if !flag("power")? => json!(0),
            CurrentClimate => json!(match int("mode")? {
                4 => 2,
                1 => 3,
                _ => 1,
            }),
            TargetClimate => json!(match int("mode")? {
                4 => 1,
                1 => 2,
                _ => 0,
            }),
            Ambient => num("ambientTemp")?,
            Setpoint => json!(num("temperature")?.as_f64().unwrap().round() as i64),
            Swing => json!(u8::from(
                int("verticalFixation")? == 0 || int("horizontalFixation")? == 0
            )),
            AcFan if !flag("power")? => json!(0),
            AcFan => json!(match int("fanSpeed")? {
                3 => 25,
                2 => 50,
                1 => 75,
                4 => 100,
                _ => 0,
            }),
            Display => json!(flag("display")?),
            ComfortableWind => json!(false),
            Preset(key) => json!(flag("power")? && flag(key)?),
            CurrentPurifier => json!(if flag("power")? { 2 } else { 0 }),
            TargetPurifier => json!(u8::from(int("mode")? == 0)),
            PurifierFan if !flag("power")? => json!(0),
            PurifierFan => {
                let percent = if int("mode")? == 5 {
                    (int("favorite_level")? as f64 + 1.0) * 100.0 / 12.0
                } else {
                    (int("fan_level")? as f64 + 1.0) * 100.0 / 3.0
                };
                json!(percent.round().clamp(0.0, 100.0) as u8)
            }
            AirQuality => json!(int("air_quality")?.saturating_add(1).min(5)),
            Particles => num("pm25")?,
            FilterAlarm => json!(u8::from(int("filter")? == 0)),
            FilterLife => num("filter")?,
            Temperature => num("temperature")?,
            Humidity => num("humidity")?,
            Exit => json!(flag("on")?),
        })
    }

    pub fn command(self, value: &Value) -> Result<Action, Error> {
        use Field::*;
        let bit = || boolean(value).map(u8::from);
        let percent = || within(value, 0.0, 100.0);
        Ok(match self {
            Power => Action::Aircon(json!({"power":bit()?})),
            TargetClimate => {
                let mode = [0, 4, 1][integer(value, 2)? as usize];
                Action::Aircon(json!({"mode":mode}))
            }
            Setpoint => {
                Action::Aircon(json!({"temperature":within(value,16.0,32.0)?.round() as u8}))
            }
            Swing => {
                let fixation = if bit()? == 1 { 0 } else { 7 };
                Action::Aircon(json!({"verticalFixation":fixation,"horizontalFixation":fixation}))
            }
            AcFan => {
                let pct = percent()?;
                let fan = if pct == 0.0 {
                    0
                } else if pct <= 37.0 {
                    3
                } else if pct <= 62.0 {
                    2
                } else if pct <= 87.0 {
                    1
                } else {
                    4
                };
                Action::Aircon(json!({"fanSpeed":fan,"turbo":u8::from(fan == 4),"mute":0}))
            }
            Display => Action::Aircon(json!({"display":bit()?})),
            ComfortableWind => {
                return Err("comfortable wind is unavailable in the local protocol".into());
            }
            Preset(key) => {
                let mut preset = json!({"sleep":0,"health":0,"clean":0,"mildew":0});
                preset[key] = json!(bit()?);
                Action::Aircon(preset)
            }
            PurifierPower => Action::Purifier(if bit()? == 1 { "on" } else { "off" }.into()),
            TargetPurifier => Action::Purifier(if bit()? == 1 { "auto" } else { "manual" }.into()),
            PurifierFan => {
                let percent = percent()?;
                if percent == 0.0 {
                    Action::Purifier("off".into())
                } else {
                    let level = ((percent * 12.0 / 100.0).round() as i32 - 1).clamp(0, 11);
                    Action::Purifier(format!("speed-{level}"))
                }
            }
            Exit => Action::Exit(boolean(value)?),
            _ => return Err("device characteristic is read-only".into()),
        })
    }
}

fn integer(value: &Value, max: u64) -> Result<u64, Error> {
    value
        .as_u64()
        .filter(|value| *value <= max)
        .ok_or_else(|| "invalid numeric device state".into())
}
fn boolean(value: &Value) -> Result<bool, Error> {
    match value.as_bool() {
        Some(value) => Ok(value),
        None => Ok(integer(value, 1)? != 0),
    }
}
fn within(value: &Value, min: f64, max: f64) -> Result<f64, Error> {
    value
        .as_f64()
        .filter(|value| (min..=max).contains(value))
        .ok_or_else(|| "invalid device setting range".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_aircon_off_preserves_its_fan_setting() {
        let Action::Aircon(change) = Field::Power.command(&json!(0)).unwrap() else {
            panic!("expected air conditioner command");
        };
        assert_eq!(change, json!({"power":0}));
        assert_eq!(
            Field::AcFan
                .readable(&json!({"power":0,"fanSpeed":3}))
                .unwrap(),
            json!(0)
        );
    }
}
