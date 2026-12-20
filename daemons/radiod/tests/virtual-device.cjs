// Companion to herdsman_virtual_device. Never send these commands to a live radio.
const assert = require("node:assert/strict");
const {once} = require("node:events");
const {Adapter} = require("zigbee-herdsman/dist/adapter/adapter");
const {setLogger, Zdo, Zcl} = require("zigbee-herdsman");
setLogger({debug() {}, info() {}, warning: console.warn, error: console.error});

async function run() {
    const port = Number(process.argv[2]);
    assert.ok(port > 0 && port !== 6638);
    const adapter = await Adapter.create(
        {channelList: [11], panID: 0x1234, extendedPanID: Buffer.alloc(8), networkKey: Buffer.alloc(16)},
        {adapter: "zigate", path: `tcp://127.0.0.1:${port}`}, undefined, {disableLED: false},
    );
    try {
        await adapter.start();
        const announcement = once(adapter, "deviceJoined");
        await adapter.permitJoin(30);
        await adapter.getNetworkParameters();
        const [{networkAddress, ieeeAddr}] = await announcement;
        assert.equal(networkAddress, 0x1234);
        assert.equal(ieeeAddr, "0x0102030405060708");
        async function request(cluster, ...args) {
            const payload = Zdo.Buffalo.buildRequest(false, cluster, ...args);
            const [status, response] = await adapter.sendZdo(ieeeAddr, networkAddress, cluster, payload, false);
            assert.equal(status, 0);
            return response;
        }
        const active = await request(Zdo.ClusterId.ACTIVE_ENDPOINTS_REQUEST, networkAddress);
        assert.deepEqual(active.endpointList, [1]);
        const simple = await request(Zdo.ClusterId.SIMPLE_DESCRIPTOR_REQUEST, networkAddress, 1);
        assert.equal(simple.profileId, 0x0104);
        assert.deepEqual(simple.inClusterList, [6]);
        await request(Zdo.ClusterId.BIND_REQUEST, ieeeAddr, 1, 6, 3, "0x0807060504030201", 0, 1);
        const read = Zcl.Frame.create(Zcl.FrameType.GLOBAL, Zcl.Direction.CLIENT_TO_SERVER, true,
            undefined, 0x23, "read", "genOnOff", [{attrId: 0}], {});
        const result = await adapter.sendZclFrameToEndpoint(ieeeAddr, networkAddress, 1, read, 2000, false, true);
        assert.equal(result.linkquality, 174);
        assert.deepEqual([...result.data], [0x18,0x23,1,0,0,0,0x10,1]);
    } finally {
        await adapter.stop();
    }
}

const timer = setTimeout(() => process.exit(1), 12000);
run().catch((e) => {console.error(e); process.exitCode = 1;}).finally(() => clearTimeout(timer));
