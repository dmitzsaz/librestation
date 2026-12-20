// Only point this at ls-radiod in dual/zigbee mode. A physical ZiGate
// would interpret startup commands differently, including reset and key setup.
const assert = require("node:assert/strict");
const {mkdtempSync, rmSync} = require("node:fs");
const {tmpdir} = require("node:os");
const {join} = require("node:path");
const {Controller, setLogger} = require("zigbee-herdsman");
setLogger({debug() {}, info() {}, warning: console.warn, error: console.error});

const channel = Number(process.env.ZIGBEE_CHANNEL || 11);
const dir = mkdtempSync(join(tmpdir(), "orion-controller-"));
const controller = new Controller({
    databasePath: join(dir, "database.db"),
    network: {channelList: [channel], panID: 0x1234},
    transport: {adapter: "zigate", path: process.env.ZIGBEE_URL || "tcp://127.0.0.1:16638"},
    adapter: {disableLED: false},
});

async function probe() {
    assert.equal(await controller.start(), "resumed");
    const {adapter} = controller;
    const initial = await adapter.getNetworkParameters();
    assert.equal(initial.channel, channel);
    const ieee = await adapter.getCoordinatorIEEE();
    assert.match(ieee, /^0x[0-9a-f]{16}$/i);
    const coordinator = controller.getDevicesByType("Coordinator")[0];
    assert.equal(coordinator.ieeeAddr, ieee);
    assert.equal(coordinator.getEndpoint(1).profileID, 0x0104);
    for (let i=0; i<10; i++) {
        assert.deepEqual(await adapter.getNetworkParameters(), initial);
    }
    console.log("Zigbee coordinator resumed", {channel, version: await adapter.getCoordinatorVersion()});
}

probe().catch((e) => {
    console.error(e);
    process.exitCode = 1;
}).finally(async () => {
    // Controller.stop() sends a broadcast to disable joining. Only close
    // the transport, with no change to the network's current join policy.
    clearInterval(controller.backupTimer);
    clearInterval(controller.databaseSaveTimer);
    await controller.adapter?.stop();
    rmSync(dir, {recursive: true, force: true});
});
