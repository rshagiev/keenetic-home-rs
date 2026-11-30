// Export the published graph using the installed HAP-NodeJS version.
// The input includes a redacted configuration, accessory cache, and ID cache.
'use strict';

const { readFileSync, writeFileSync } = require('node:fs');
const { join, resolve } = require('node:path');
const { createHash } = require('node:crypto');

async function exportLayout(snapshot, root) {
  const hap = require(root);
  const { Accessory, Bridge, Characteristic: C, Service: S, uuid } = hap;
  const { AccessoryInfo } = require(join(root, 'dist/lib/model/AccessoryInfo.js'));
  const { bridge, ids, cache, accessories, versions, config } = snapshot;
  if (bridge.port !== 52163 || !/^[0-9A-F]{2}(:[0-9A-F]{2}){5}$/.test(bridge.username) ||
      versions.hb !== '2.5.0' || hap.HAPLibraryVersion() !== versions.hap ||
      !Number.isInteger(config.configVersion) || !/^[a-f0-9]{40}$/.test(config.configHash)) {
    throw new Error('Unexpected main bridge metadata');
  }
  if (accessories.length !== 1 || accessories[0].accessory !== 'KN1012ExitScene') {
    throw new Error('Expected one configured exit accessory');
  }
  const layout = new Bridge(bridge.name, uuid.generate('HomeBridge'));
  const info = layout.getService(S.AccessoryInformation);
  if (config.displayName) info.setCharacteristic(C.Name, config.displayName);
  info.setCharacteristic(C.Manufacturer, bridge.manufacturer || 'homebridge.io');
  info.setCharacteristic(C.Model, bridge.model || 'homebridge');
  info.setCharacteristic(C.SerialNumber, bridge.serialNumber || bridge.username);
  info.setCharacteristic(C.FirmwareRevision, bridge.firmwareRevision || versions.hb);
  layout.addService(S.ProtocolInformation).setCharacteristic(C.Version, '1.1.0');

  const { name, accessory, uuid_base } = accessories[0];
  const exit = new Accessory(name, uuid.generate(`${accessory}:${uuid_base || name}`));
  exit.addService(S.Switch, name);
  layout.addBridgedAccessory(exit);
  const roleByAccessory = new Map([[exit, 'exit']]);
  const seen = new Set();
  for (const row of cache) {
    const role = {
      'homebridge-ac-freedom:AcFreedom': 'aircon',
      'homebridge-kn1012-local-devices:KN1012LocalDevices': 'purifier',
    }[`${row.plugin}:${row.platform}`];
    if (!role || seen.has(role)) throw new Error('Unexpected accessory cache entry');
    seen.add(role);
    const accessory = Accessory.deserialize(row);
    layout.addBridgedAccessory(accessory);
    roleByAccessory.set(accessory, role);
  }
  if (seen.size !== 2) throw new Error('Required purifier or air conditioner is missing');
  function existingID(key) {
    const id = ids[key];
    if (!Number.isSafeInteger(id) || id <= 0) throw new Error('Missing assigned HAP ID for ' + key);
    return id;
  }
  layout._assignIDs({
    getAID: existingID,
    getIID: (name, service, subtype, characteristic) =>
      existingID([name, service, subtype, characteristic].filter(Boolean).join('|')),
  });
  const canonical = AccessoryInfo.canonicalizeConfiguration(layout.internalHAPRepresentation(false));
  const computed = createHash('sha1').update(JSON.stringify(canonical)).digest('hex');
  if (computed !== config.configHash) throw new Error('Reconstructed graph differs from published configuration hash');

  const roles = {};
  const subtypes = {};
  for (const [accessory, role] of roleByAccessory) {
    roles[accessory.aid] = role;
    for (const service of accessory.services) {
      if (service.subtype) subtypes[`${accessory.aid}.${service.iid}`] = service.subtype;
    }
  }
  return {
    username: bridge.username,
    port: bridge.port,
    configuration: config.configVersion,
    graph_sha1: computed,
    roles,
    subtypes,
    accessories: await layout.toHAP(undefined, false),
  };
}

function capture(state, homebridge, hapRoot) {
  const json = (...segments) => JSON.parse(readFileSync(join(...segments), 'utf8'));
  const { bridge, accessories } = json(state, 'config.json');
  const { username, port, name, manufacturer, model, serialNumber, firmwareRevision } = bridge;
  if (!/^[0-9A-F]{2}(:[0-9A-F]{2}){5}$/.test(username)) throw new Error('Invalid bridge identity');
  const suffix = username.replaceAll(':', '');
  const { configHash, configVersion, displayName } = json(state, 'persist', `AccessoryInfo.${suffix}.json`);
  const ids = json(state, 'persist', `IdentifierCache.${suffix}.json`).cache;
  const cache = json(state, 'accessories', 'cachedAccessories');
  return {
    bridge: { username, port, name, manufacturer, model, serialNumber, firmwareRevision },
    ids,
    cache,
    accessories: accessories.map(({ accessory, name, uuid_base }) => ({ accessory, name, uuid_base })),
    versions: {
      hb: json(homebridge, 'package.json').version,
      hap: json(hapRoot, 'package.json').version,
    },
    config: { configHash, configVersion, displayName },
  };
}

async function main() {
  const [mode, first, second, output] = process.argv.slice(2);
  if (!(first && second && output)) {
    throw new Error('Usage: export.cjs capture STATE HOMEBRIDGE OUTPUT | snapshot SNAPSHOT HAP_NODEJS OUTPUT');
  }
  let snapshot, hapRoot;
  if (mode === 'capture') {
    const homebridge = resolve(second);
    hapRoot = join(homebridge, 'node_modules', '@homebridge', 'hap-nodejs');
    snapshot = capture(resolve(first), homebridge, hapRoot);
  } else if (mode === 'snapshot') {
    hapRoot = resolve(second);
    snapshot = JSON.parse(readFileSync(first, 'utf8'));
  } else {
    throw new Error('Expected capture or snapshot');
  }
  const graph = await exportLayout(snapshot, hapRoot);
  writeFileSync(output, JSON.stringify(graph), { flag: 'wx', mode: 0o600 });
}

if (require.main === module) {
  main().catch(error => {
    console.error('Main bridge layout: ' + error.message);
    process.exitCode = 1;
  });
}
module.exports = { exportLayout };
