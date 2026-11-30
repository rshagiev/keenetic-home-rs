use crate::{Error, devices::Driver, graph::AccessorySpec, mapping::Field};
use futures::FutureExt;
use hap::{
    accessory::HapAccessory,
    characteristic::{Format, HapCharacteristic, Perm},
    service::HapService,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

#[derive(Copy, Clone, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Aircon,
    Purifier,
    Exit,
}

#[derive(Deserialize)]
pub struct Layout {
    pub username: String,
    pub port: u16,
    pub configuration: u64,
    pub graph_sha1: String,
    roles: BTreeMap<u64, Role>,
    subtypes: BTreeMap<String, String>,
    accessories: Vec<AccessorySpec>,
}

pub type Accessory = crate::graph::Accessory<Role>;

impl Layout {
    pub fn build(self) -> Result<Vec<Accessory>, Error> {
        if self.port != 52163
            || !(1..=65_535).contains(&self.configuration)
            || self.graph_sha1.len() != 40
            || !self.graph_sha1.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("invalid main bridge identity metadata".into());
        }
        if self.accessories.first().map(|entry| entry.aid) != Some(1)
            || self.accessories.len() != 4
            || self.roles.len() != 3
            || self.roles.values().copied().collect::<HashSet<_>>().len() != 3
        {
            return Err(
                "expected a bridge, an air conditioner, a purifier, and the exit switch".into(),
            );
        }
        let mut aids = HashSet::new();
        let mut subtypes = self.subtypes;
        let count = self.accessories.len();
        let mut accessories = Vec::with_capacity(count);
        for (index, spec) in self.accessories.into_iter().enumerate() {
            let role = self.roles.get(&spec.aid).copied();
            if spec.aid == 0 || !aids.insert(spec.aid) || (index == 0) == role.is_some() {
                return Err("invalid main bridge accessory ID or role".into());
            }
            let expected = match role {
                None => &["3E", "A2"][..],
                Some(Role::Aircon) => &["3E", "BC", "B7", "49", "49", "49", "49", "49", "49"][..],
                Some(Role::Purifier) => &["3E", "BB", "8D", "BA", "8A", "82"][..],
                Some(Role::Exit) => &["3E", "49"][..],
            };
            let mut actual: Vec<_> = spec
                .services
                .iter()
                .map(|service| service.kind.as_str())
                .collect();
            actual.sort_unstable();
            let mut expected = expected.to_vec();
            expected.sort_unstable();
            if actual != expected {
                return Err("unexpected services on main bridge accessory".into());
            }
            for service in &spec.services {
                let subtype = subtypes.get(&format!("{}.{}", spec.aid, service.iid));
                if role == Some(Role::Aircon)
                    && service.kind == "49"
                    && !matches!(
                        subtype.map(String::as_str),
                        Some("sleep" | "display" | "health" | "clean" | "eco" | "comfwind")
                    )
                {
                    return Err("invalid air conditioner switch subtype".into());
                }
            }
            accessories.push(spec.build(role, &mut subtypes)?);
        }
        if !subtypes.is_empty() {
            return Err("main bridge service subtype refers to unknown service".into());
        }
        Ok(accessories)
    }
}

pub type Fields = Vec<(u64, u64, Field)>;

impl Accessory {
    pub async fn bind(&mut self, driver: &Arc<Driver>, role: Role) -> Result<Fields, Error> {
        let mut fields = Vec::new();
        for service in &mut self.services {
            let service_type = service.kind.to_string();
            for characteristic in &mut service.characteristics {
                let characteristic_type = characteristic.get_type().to_string();
                let field = Field::from_graph(
                    role,
                    &service_type,
                    &characteristic_type,
                    service.subtype.as_deref(),
                );
                let perms = characteristic.get_perms();
                let Some(field) = field else {
                    if perms.contains(&Perm::Events)
                        || (perms.contains(&Perm::PairedWrite) && characteristic_type != "14")
                    {
                        return Err("main bridge has an unmapped device characteristic".into());
                    }
                    continue;
                };
                if characteristic.get_format() == Format::Bool {
                    let initial = characteristic.get_value().await?;
                    if let Some(value) = initial.as_u64().filter(|value| *value <= 1) {
                        characteristic.store_value(Value::Bool(value != 0)).await?;
                    }
                }
                if perms.contains(&Perm::PairedRead) {
                    let driver = driver.clone();
                    characteristic.on_read_async(Some(move || {
                        let driver = driver.clone();
                        async move {
                            let status = driver.read().await?;
                            Ok(Some(field.readable(&status)?))
                        }
                        .boxed()
                    }));
                }
                if perms.contains(&Perm::PairedWrite) {
                    let driver = driver.clone();
                    characteristic.on_update_async(Some(move |_, value: Value| {
                        let driver = driver.clone();
                        async move { driver.write(field.command(&value)?).await }.boxed()
                    }));
                }
                fields.push((service.iid, characteristic.get_id(), field));
            }
        }
        Ok(fields)
    }
}

pub fn refresh(
    bridge: Arc<futures::lock::Mutex<Box<dyn HapAccessory>>>,
    driver: Arc<Driver>,
    fields: Fields,
) {
    let mut updates = driver.subscribe();
    driver.poll();
    tokio::spawn(async move {
        loop {
            let mut bridge = bridge.lock().await;
            let sample = updates.borrow_and_update().clone();
            if let Some(sample) = sample {
                for (service_id, iid, field) in &fields {
                    let Some(service) = bridge
                        .get_mut_services()
                        .into_iter()
                        .find(|service| service.get_id() == *service_id)
                    else {
                        continue;
                    };
                    let Some(characteristic) = service
                        .get_mut_characteristics()
                        .into_iter()
                        .find(|characteristic| characteristic.get_id() == *iid)
                    else {
                        continue;
                    };
                    if let Ok(value) = field.readable(&sample) {
                        let _ = characteristic.store_value(value).await;
                    }
                }
            }
            drop(bridge);
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
}
