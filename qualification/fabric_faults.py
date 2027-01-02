"""Real controller exercises for a disposable initialized two-fabric instance."""
import asyncio


async def verify(controllers, manager, node, root, phase):
    from chip.clusters import Objects as C

    fabrics = C.OperationalCredentials
    count = fabrics.Attributes.CommissionedFabrics
    if phase == "fault-commission":
        window = await controllers[0].OpenCommissioningWindow(node, 300, 1000, 1536, 1)
        ca = manager.NewCertificateAuthority()
        # From here the node cannot save: its state is written beside the old
        # record and renamed over it.
        (root / "state/fabrics/weft").chmod(0o500)
        admin = ca.NewFabricAdmin(vendorId=0xfff1, fabricId=len(manager.activeCaList))
        ctrl = admin.NewController(nodeId=112234, paaTrustStorePath=str(root / "paa"))
        try:
            await asyncio.wait_for(ctrl.CommissionIP("::1", window.setupPinCode, node), 60)
        except Exception:
            # The caller also verifies the actual storage failure, process exit and
            # durable credentials. A lost commissioning response alone is insufficient.
            return
        raise AssertionError("Commissioning succeeded despite the injected storage failure")

    for ctrl in controllers:
        async with asyncio.timeout(30):
            while True:
                try:
                    data = await ctrl.ReadAttribute(node, [(0, count)])
                    break
                except Exception:
                    await asyncio.sleep(.25)
        assert data[0][fabrics][count] == 2, data[0][fabrics][count]
    print("PASS durable recovery: both original fabrics answer and the failed fabric is absent", flush=True)
