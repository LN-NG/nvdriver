/* Pre-6.0 adapter build: the aperture helper exists only inside DRM, so a
 * runtime open must refuse instead of claiming hardware it never took over. */
#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_FIXTURE_NO_APERTURE_HANDOFF
#include "../../kernel-open/nvidia/pci_adapter.c"
#include <stdio.h>

#ifdef NV_RS_HAS_APERTURE_HANDOFF
#error "this fixture must compile the no-aperture-handoff branch"
#endif

static struct pci_driver own = {"nvidia_rs"};
static unsigned int checks;
#define CHECK(v) do { assert(v); checks++; } while (0)

static struct pci_dev initial(void)
{
    struct pci_dev p = {0};
    p.driver = &own;
    p.vendor = 0x10de;
    p.class = 0x030200;
    p.references = 1;
    p.start = 0x100000;
    p.length = sizeof mmio;
    p.flags = IORESOURCE_MEM;
    return p;
}

int main(void)
{
    struct pci_dev p = initial();
    struct nv_rs_pci *lease = (void *)1;
    current = &p;
    (void)current;
    /* The mock handoff is reachable in this build; the runtime open must not
     * reach it, so count the calls it sees. */
    console_handoff_error = -ENXIO;
    CHECK(aperture_remove_conflicting_pci_devices(&p, "nvidia_rs") == -ENXIO);
    console_handoff_error = 0;
    unsigned int handoffs = console_handoffs;

    CHECK(nv_rs_pci_open_runtime(&p, &lease) == -EOPNOTSUPP && lease == NULL);
    CHECK(console_handoffs == handoffs);
    CHECK(p.references == 1 && p.enables == 0 && p.region == 0 && p.mappings == 0 && allocations == 0);

    /* The diagnostic open keeps its own path and still never hands off. */
    lease = NULL;
    CHECK(!nv_rs_pci_open(&p, &lease) && lease != NULL);
    CHECK(console_handoffs == handoffs);
    CHECK(p.references == 2 && p.region && p.enables == 1 && p.mappings == 1);
    nv_rs_pci_put(lease);
    CHECK(p.references == 1 && p.enables == 0 && p.region == 0 && p.mappings == 0 && allocations == 0);

    printf("{\"pre_6_0_pci_mock_checks\":%u,\"physical_device_access\":false}\n", checks);
    return 0;
}
