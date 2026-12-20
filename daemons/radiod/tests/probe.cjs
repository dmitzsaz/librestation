// Read-only compatibility check with the ZoH driver used by Zigbee2MQTT.
// Never call start() here: it would reset the radio stack.
const {mkdtempSync, rmdirSync} = require("node:fs");
const {tmpdir} = require("node:os");
const {join} = require("node:path");
const {Adapter} = require("zigbee-herdsman/dist/adapter/adapter");
const {readPropertyAi, readPropertyb, readPropertyi} = require("zigbee-on-host/dist/spinel/spinel");
const {setLogger} = require("zigbee-on-host/dist/utils/logger");

setLogger({debug() {}, info: console.info, warning: console.warn, error: console.error});

async function probe(dir) {
    // Constructor arguments only. No network state is loaded or sent.
    const adapter = await Adapter.create(
        {channelList: [11], panID: 0xffff, extendedPanID: Buffer.alloc(8), networkKey: Buffer.alloc(16)},
        {adapter: "zoh", path: process.env.RCP_URL || "tcp://127.0.0.1:16639"},
        join(dir, "unused.json"),
        {disableLED: false},
    );
    try {
        await adapter.transport.open();
        const driver = adapter.driver;
        const get = async (id, read) => read(id, (await driver.getProperty(id)).payload);
        adapter.transport.write(Buffer.from([0x7e])); // HDLC idle flag
        console.log({
            adapter: adapter.constructor.name,
            spinel: await driver.getProtocolVersion(),
            firmware: await driver.getNCPVersion(),
            interfaceType: await driver.getInterfaceType(),
            rcpApi: await driver.getRCPAPIVersion(),
            minHostApi: await driver.getRCPMinHostAPIVersion(),
            capabilities: await get(5, readPropertyAi),
            radioCaps: await get(0x120b, readPropertyi),
            channels: [...(await driver.getProperty(0x22)).payload.subarray(1)],
            phyEnabled: await get(0x20, readPropertyb),
            rawStreamEnabled: await get(0x37, readPropertyb),
        });
    } finally {
        await adapter.transport.close();
    }
}

const dir = mkdtempSync(join(tmpdir(), "orion-probe-"));
probe(dir).finally(() => rmdirSync(dir)).catch((error) => {
    console.error(error);
    process.exitCode = 1;
});
