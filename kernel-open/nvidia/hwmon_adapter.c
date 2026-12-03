// SPDX-License-Identifier: MIT
/*
 * Native Linux /sys/class/hwmon interface for nvidia_rs.ko.
 *
 * Exposes standard lm-sensors / btop / nvtop / Prometheus node_exporter channels:
 *   - temp1_input (millidegrees C), temp1_max (slowdown mC), temp1_crit (shutdown mC)
 *   - power1_average (microwatts), power1_cap (active TGP limit microwatts)
 *   - in0_input (millivolts)
 * plus live GPU clock, utilization, and P-state sysfs attributes:
 *   - gpc_clock_mhz, mem_clock_mhz, gpu_util_pct, mem_util_pct, pstate
 *
 * On GA10x+ GSP-RM GPUs, reading any sensor transparently refreshes telemetry from
 * GSP-RM (rate-limited by `hwmon_poll_ms`, default 500 ms, 0 = passive NVML mirror only),
 * making /sys/class/hwmon standalone without requiring an NVML daemon.
 */
#include <linux/atomic.h>
#include <linux/build_bug.h>
#include <linux/device.h>
#include <linux/hwmon.h>
#include <linux/hwmon-sysfs.h>
#include <linux/jiffies.h>
#include <linux/limits.h>
#include <linux/minmax.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/spinlock.h>
#include <linux/sysfs.h>
#include "hwmon_adapter.h"

#define NV_RS_HWMON_MAX_GPUS 32
#define NV_RS_HWMON_POLL_MAX_MS 60000u

static_assert(sizeof(struct nv_rs_hwmon_sample) == 56,
              "nv_rs_hwmon_sample ABI mismatch with Rust HwmonSample");

static unsigned int hwmon_poll_ms = 500;
module_param(hwmon_poll_ms, uint, 0644);
MODULE_PARM_DESC(hwmon_poll_ms,
                 "Minimum interval (ms) between active GSP-RM hwmon polls on sysfs read (default 500, 0 = passive mirror only)");

extern void nv_rs_rmapi_node_lock(void);
extern void nv_rs_rmapi_node_unlock(void);
extern int nv_rs_ga10x_hwmon_poll(u32 gpu_id, struct nv_rs_hwmon_sample *out);

struct nv_rs_hwmon_slot {
    bool in_use;
    u32 gpu_id;
    struct device *dev;
    struct device *hwmon_dev;
    struct mutex poll_lock;
    spinlock_t sample_lock;
    u64 mirror_seq;
    bool has_poll;
    unsigned long last_poll_jiffies;
    atomic_t valid_mask;
    atomic_t temp_mc;
    atomic_t temp_max_mc;
    atomic_t temp_crit_mc;
    atomic64_t power_uw;
    atomic64_t power_cap_uw;
    atomic_t volt_mv;
    atomic_t gpc_mhz;
    atomic_t mem_mhz;
    atomic_t gpu_util_pct;
    atomic_t mem_util_pct;
    atomic_t pstate;
};

static DEFINE_MUTEX(nv_rs_hwmon_lock);
static struct nv_rs_hwmon_slot nv_rs_hwmon_slots[NV_RS_HWMON_MAX_GPUS];

static u32 nv_rs_hwmon_gpu_id(struct pci_dev *pdev)
{
    return (((u32)pci_domain_nr(pdev->bus) & 0xffffu) << 16) |
           ((u32)pdev->bus->number << 8) |
           (u32)PCI_SLOT(pdev->devfn);
}

static void nv_rs_hwmon_apply_sample(struct nv_rs_hwmon_slot *slot,
                                     const struct nv_rs_hwmon_sample *s)
{
    u32 m = s->valid_mask;

    if (!m)
        return;
    if (m & NV_RS_HWMON_VALID_TEMP)
        atomic_set(&slot->temp_mc, s->temp_mc);
    if (m & NV_RS_HWMON_VALID_TEMP_MAX)
        atomic_set(&slot->temp_max_mc, s->temp_max_mc);
    if (m & NV_RS_HWMON_VALID_TEMP_CRIT)
        atomic_set(&slot->temp_crit_mc, s->temp_crit_mc);
    if (m & NV_RS_HWMON_VALID_POWER)
        atomic64_set(&slot->power_uw, (s64)s->power_uw);
    if (m & NV_RS_HWMON_VALID_POWER_CAP)
        atomic64_set(&slot->power_cap_uw, (s64)s->power_cap_uw);
    if (m & NV_RS_HWMON_VALID_VOLT)
        atomic_set(&slot->volt_mv, (int)s->volt_mv);
    if (m & NV_RS_HWMON_VALID_GPC_CLK)
        atomic_set(&slot->gpc_mhz, (int)s->gpc_mhz);
    if (m & NV_RS_HWMON_VALID_MEM_CLK)
        atomic_set(&slot->mem_mhz, (int)s->mem_mhz);
    if (m & NV_RS_HWMON_VALID_GPU_UTIL)
        atomic_set(&slot->gpu_util_pct, (int)s->gpu_util_pct);
    if (m & NV_RS_HWMON_VALID_MEM_UTIL)
        atomic_set(&slot->mem_util_pct, (int)s->mem_util_pct);
    if (m & NV_RS_HWMON_VALID_PSTATE)
        atomic_set(&slot->pstate, (int)s->pstate);
    atomic_or((int)m, &slot->valid_mask);
}

static void nv_rs_hwmon_maybe_refresh(struct nv_rs_hwmon_slot *slot)
{
    unsigned int poll_ms = READ_ONCE(hwmon_poll_ms);
    unsigned long ttl;
    unsigned long flags;
    struct nv_rs_hwmon_sample sample;
    u64 seq_before;
    u32 gpu_id;
    int rc;

    if (!slot || poll_ms == 0)
        return;
    if (poll_ms > NV_RS_HWMON_POLL_MAX_MS)
        poll_ms = NV_RS_HWMON_POLL_MAX_MS;
    ttl = msecs_to_jiffies(poll_ms);

    if (READ_ONCE(slot->has_poll) &&
        time_before(jiffies, READ_ONCE(slot->last_poll_jiffies) + ttl))
        return;

    mutex_lock(&slot->poll_lock);
    if (READ_ONCE(slot->has_poll) &&
        time_before(jiffies, READ_ONCE(slot->last_poll_jiffies) + ttl)) {
        mutex_unlock(&slot->poll_lock);
        return;
    }

    gpu_id = READ_ONCE(slot->gpu_id);
    memset(&sample, 0, sizeof(sample));
    /* Lock order: poll_lock -> rmapi_node_lock -> sample_lock. */
    nv_rs_rmapi_node_lock();
    spin_lock_irqsave(&slot->sample_lock, flags);
    seq_before = slot->mirror_seq;
    spin_unlock_irqrestore(&slot->sample_lock, flags);
    rc = nv_rs_ga10x_hwmon_poll(gpu_id, &sample);
    if (rc == 0) {
        spin_lock_irqsave(&slot->sample_lock, flags);
        if (slot->mirror_seq == seq_before)
            nv_rs_hwmon_apply_sample(slot, &sample);
        spin_unlock_irqrestore(&slot->sample_lock, flags);
    }
    nv_rs_rmapi_node_unlock();

    WRITE_ONCE(slot->last_poll_jiffies, jiffies);
    WRITE_ONCE(slot->has_poll, true);
    mutex_unlock(&slot->poll_lock);
}

static umode_t nv_rs_hwmon_is_visible(const void *drvdata,
                                      enum hwmon_sensor_types type,
                                      u32 attr,
                                      int channel)
{
    (void)drvdata;
    if (channel != 0)
        return 0;
    switch (type) {
    case hwmon_temp:
        if (attr == hwmon_temp_input || attr == hwmon_temp_max || attr == hwmon_temp_crit)
            return 0444;
        return 0;
    case hwmon_power:
        if (attr == hwmon_power_average || attr == hwmon_power_cap)
            return 0444;
        return 0;
    case hwmon_in:
        if (attr == hwmon_in_input)
            return 0444;
        return 0;
    default:
        return 0;
    }
}

static int nv_rs_hwmon_read(struct device *dev,
                            enum hwmon_sensor_types type,
                            u32 attr,
                            int channel,
                            long *val)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    u32 mask;

    if (!slot || channel != 0)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    mask = (u32)atomic_read(&slot->valid_mask);

    switch (type) {
    case hwmon_temp:
        if (attr == hwmon_temp_input) {
            if (!(mask & NV_RS_HWMON_VALID_TEMP))
                return -ENODATA;
            *val = atomic_read(&slot->temp_mc);
            return 0;
        }
        if (attr == hwmon_temp_max) {
            if (!(mask & NV_RS_HWMON_VALID_TEMP_MAX))
                return -ENODATA;
            *val = atomic_read(&slot->temp_max_mc);
            return 0;
        }
        if (attr == hwmon_temp_crit) {
            if (!(mask & NV_RS_HWMON_VALID_TEMP_CRIT))
                return -ENODATA;
            *val = atomic_read(&slot->temp_crit_mc);
            return 0;
        }
        return -EOPNOTSUPP;
    case hwmon_power:
        if (attr == hwmon_power_average) {
            s64 uw;

            if (!(mask & NV_RS_HWMON_VALID_POWER))
                return -ENODATA;
            uw = atomic64_read(&slot->power_uw);
            if (uw <= 0)
                return -ENODATA;
            *val = (long)uw;
            return 0;
        }
        if (attr == hwmon_power_cap) {
            s64 cap;

            if (!(mask & NV_RS_HWMON_VALID_POWER_CAP))
                return -ENODATA;
            cap = atomic64_read(&slot->power_cap_uw);
            if (cap <= 0)
                return -ENODATA;
            *val = (long)cap;
            return 0;
        }
        return -EOPNOTSUPP;
    case hwmon_in:
        if (attr == hwmon_in_input) {
            if (!(mask & NV_RS_HWMON_VALID_VOLT))
                return -ENODATA;
            *val = atomic_read(&slot->volt_mv);
            return 0;
        }
        return -EOPNOTSUPP;
    default:
        return -EOPNOTSUPP;
    }
}

static const struct hwmon_channel_info *nv_rs_hwmon_info[] = {
    HWMON_CHANNEL_INFO(temp, HWMON_T_INPUT | HWMON_T_MAX | HWMON_T_CRIT),
    HWMON_CHANNEL_INFO(power, HWMON_P_AVERAGE | HWMON_P_CAP),
    HWMON_CHANNEL_INFO(in, HWMON_I_INPUT),
    NULL,
};

static const struct hwmon_ops nv_rs_hwmon_ops = {
    .is_visible = nv_rs_hwmon_is_visible,
    .read = nv_rs_hwmon_read,
};

static const struct hwmon_chip_info nv_rs_hwmon_chip_info = {
    .ops = &nv_rs_hwmon_ops,
    .info = nv_rs_hwmon_info,
};

static ssize_t gpc_clock_mhz_show(struct device *dev,
                                  struct device_attribute *attr,
                                  char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    (void)attr;
    if (!slot)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    if (!((u32)atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_GPC_CLK))
        return -ENODATA;
    return sysfs_emit(buf, "%d\n", atomic_read(&slot->gpc_mhz));
}
static DEVICE_ATTR_RO(gpc_clock_mhz);

static ssize_t mem_clock_mhz_show(struct device *dev,
                                  struct device_attribute *attr,
                                  char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    (void)attr;
    if (!slot)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    if (!((u32)atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_MEM_CLK))
        return -ENODATA;
    return sysfs_emit(buf, "%d\n", atomic_read(&slot->mem_mhz));
}
static DEVICE_ATTR_RO(mem_clock_mhz);

static ssize_t gpu_util_pct_show(struct device *dev,
                                 struct device_attribute *attr,
                                 char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    (void)attr;
    if (!slot)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    if (!((u32)atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_GPU_UTIL))
        return -ENODATA;
    return sysfs_emit(buf, "%d\n", atomic_read(&slot->gpu_util_pct));
}
static DEVICE_ATTR_RO(gpu_util_pct);

static ssize_t mem_util_pct_show(struct device *dev,
                                 struct device_attribute *attr,
                                 char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    (void)attr;
    if (!slot)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    if (!((u32)atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_MEM_UTIL))
        return -ENODATA;
    return sysfs_emit(buf, "%d\n", atomic_read(&slot->mem_util_pct));
}
static DEVICE_ATTR_RO(mem_util_pct);

static ssize_t pstate_show(struct device *dev,
                           struct device_attribute *attr,
                           char *buf)
{
    struct nv_rs_hwmon_slot *slot = dev_get_drvdata(dev);
    (void)attr;
    if (!slot)
        return -EINVAL;
    nv_rs_hwmon_maybe_refresh(slot);
    if (!((u32)atomic_read(&slot->valid_mask) & NV_RS_HWMON_VALID_PSTATE))
        return -ENODATA;
    return sysfs_emit(buf, "P%d\n", atomic_read(&slot->pstate));
}
static DEVICE_ATTR_RO(pstate);

static struct attribute *nv_rs_hwmon_extra_attrs[] = {
    &dev_attr_gpc_clock_mhz.attr,
    &dev_attr_mem_clock_mhz.attr,
    &dev_attr_gpu_util_pct.attr,
    &dev_attr_mem_util_pct.attr,
    &dev_attr_pstate.attr,
    NULL,
};
ATTRIBUTE_GROUPS(nv_rs_hwmon_extra);

int nv_rs_hwmon_register_dev(struct device *dev, u32 gpu_id)
{
    int i;
    struct nv_rs_hwmon_slot *slot = NULL;
    struct device *hwmon;

    if (!dev)
        return -EINVAL;

    mutex_lock(&nv_rs_hwmon_lock);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        if (nv_rs_hwmon_slots[i].in_use && nv_rs_hwmon_slots[i].dev == dev) {
            mutex_unlock(&nv_rs_hwmon_lock);
            return -EEXIST;
        }
        if (!slot && !nv_rs_hwmon_slots[i].in_use)
            slot = &nv_rs_hwmon_slots[i];
    }
    if (!slot) {
        mutex_unlock(&nv_rs_hwmon_lock);
        return -ENOSPC;
    }

    mutex_init(&slot->poll_lock);
    spin_lock_init(&slot->sample_lock);
    slot->mirror_seq = 0;
    slot->gpu_id = gpu_id;
    slot->dev = dev;
    /* Start with valid_mask = 0 (-ENODATA for every sensor) until live telemetry
     * arrives; never publish fabricated placeholder readings (#141). */
    slot->has_poll = false;
    slot->last_poll_jiffies = 0;
    atomic_set(&slot->valid_mask, 0);
    atomic_set(&slot->temp_mc, 0);
    atomic_set(&slot->temp_max_mc, 0);
    atomic_set(&slot->temp_crit_mc, 0);
    atomic64_set(&slot->power_uw, 0);
    atomic64_set(&slot->power_cap_uw, 0);
    atomic_set(&slot->volt_mv, 0);
    atomic_set(&slot->gpc_mhz, 0);
    atomic_set(&slot->mem_mhz, 0);
    atomic_set(&slot->gpu_util_pct, 0);
    atomic_set(&slot->mem_util_pct, 0);
    atomic_set(&slot->pstate, 0);

    slot->in_use = true;
    hwmon = hwmon_device_register_with_info(dev, "nvdriver", slot,
                                            &nv_rs_hwmon_chip_info,
                                            nv_rs_hwmon_extra_groups);
    if (IS_ERR(hwmon)) {
        int err = PTR_ERR(hwmon);
        slot->in_use = false;
        slot->dev = NULL;
        slot->gpu_id = 0;
        mutex_unlock(&nv_rs_hwmon_lock);
        return err;
    }

    slot->hwmon_dev = hwmon;
    smp_wmb();
    WRITE_ONCE(slot->in_use, true);
    mutex_unlock(&nv_rs_hwmon_lock);
    return 0;
}

void nv_rs_hwmon_unregister_dev(struct device *dev)
{
    int i;
    if (!dev)
        return;

    mutex_lock(&nv_rs_hwmon_lock);
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        if (nv_rs_hwmon_slots[i].in_use && nv_rs_hwmon_slots[i].dev == dev) {
            struct device *hwmon = nv_rs_hwmon_slots[i].hwmon_dev;
            nv_rs_hwmon_slots[i].hwmon_dev = NULL;
            nv_rs_hwmon_slots[i].dev = NULL;
            WRITE_ONCE(nv_rs_hwmon_slots[i].gpu_id, 0);
            mutex_unlock(&nv_rs_hwmon_lock);
            if (hwmon)
                hwmon_device_unregister(hwmon);
            mutex_lock(&nv_rs_hwmon_lock);
            WRITE_ONCE(nv_rs_hwmon_slots[i].in_use, false);
            mutex_unlock(&nv_rs_hwmon_lock);
            return;
        }
    }
    mutex_unlock(&nv_rs_hwmon_lock);
}

int nv_rs_hwmon_register(struct pci_dev *pdev)
{
    if (!pdev)
        return -EINVAL;
    return nv_rs_hwmon_register_dev(&pdev->dev, nv_rs_hwmon_gpu_id(pdev));
}

void nv_rs_hwmon_unregister(struct pci_dev *pdev)
{
    if (pdev)
        nv_rs_hwmon_unregister_dev(&pdev->dev);
}

void nv_rs_hwmon_update(u32 gpu_id,
                        u32 temp_c,
                        u32 power_mw,
                        u32 volt_uv,
                        u32 gpc_mhz,
                        u32 mem_mhz,
                        u32 gpu_util_pct,
                        u32 mem_util_pct)
{
    struct nv_rs_hwmon_sample s;

    memset(&s, 0, sizeof(s));
    if (temp_c > 0 && temp_c <= 150) {
        s.temp_mc = (s32)(temp_c * 1000u);
        s.valid_mask |= NV_RS_HWMON_VALID_TEMP;
    }
    if (power_mw > 0) {
        s.power_uw = (u64)power_mw * 1000ULL;
        s.valid_mask |= NV_RS_HWMON_VALID_POWER;
    }
    if (volt_uv >= 1000u) {
        s.volt_mv = min_t(u32, volt_uv / 1000u, (u32)INT_MAX);
        s.valid_mask |= NV_RS_HWMON_VALID_VOLT;
    }
    if (gpc_mhz > 0) {
        s.gpc_mhz = min_t(u32, gpc_mhz, (u32)INT_MAX);
        s.valid_mask |= NV_RS_HWMON_VALID_GPC_CLK;
    }
    if (mem_mhz > 0) {
        s.mem_mhz = min_t(u32, mem_mhz, (u32)INT_MAX);
        s.valid_mask |= NV_RS_HWMON_VALID_MEM_CLK;
    }
    s.gpu_util_pct = gpu_util_pct > 100 ? 100 : gpu_util_pct;
    s.mem_util_pct = mem_util_pct > 100 ? 100 : mem_util_pct;
    s.valid_mask |= NV_RS_HWMON_VALID_GPU_UTIL | NV_RS_HWMON_VALID_MEM_UTIL;
    nv_rs_hwmon_update_sample(gpu_id, &s);
}

void nv_rs_hwmon_update_sample(u32 gpu_id, const struct nv_rs_hwmon_sample *sample)
{
    int i;

    if (!sample || !sample->valid_mask)
        return;
    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];
        if (READ_ONCE(slot->in_use)) {
            smp_rmb();
            if (READ_ONCE(slot->gpu_id) == gpu_id) {
                unsigned long flags;
                spin_lock_irqsave(&slot->sample_lock, flags);
                slot->mirror_seq++;
                nv_rs_hwmon_apply_sample(slot, sample);
                spin_unlock_irqrestore(&slot->sample_lock, flags);
                return;
            }
        }
    }
}

void nv_rs_hwmon_mark_polled(u32 gpu_id)
{
    int i;

    for (i = 0; i < NV_RS_HWMON_MAX_GPUS; i++) {
        struct nv_rs_hwmon_slot *slot = &nv_rs_hwmon_slots[i];
        if (READ_ONCE(slot->in_use)) {
            smp_rmb();
            if (READ_ONCE(slot->gpu_id) == gpu_id) {
                WRITE_ONCE(slot->last_poll_jiffies, jiffies);
                WRITE_ONCE(slot->has_poll, true);
                return;
            }
        }
    }
}

void nv_rs_hwmon_set_limits(u32 gpu_id,
                            u32 power_cap_mw,
                            u32 temp_max_c,
                            u32 temp_crit_c)
{
    struct nv_rs_hwmon_sample s;

    memset(&s, 0, sizeof(s));
    if (power_cap_mw != 0) {
        s.power_cap_uw = (u64)power_cap_mw * 1000ULL;
        s.valid_mask |= NV_RS_HWMON_VALID_POWER_CAP;
    }
    if (temp_max_c != 0) {
        s.temp_max_mc = (s32)(min_t(u32, temp_max_c, (u32)(INT_MAX / 1000)) * 1000u);
        s.valid_mask |= NV_RS_HWMON_VALID_TEMP_MAX;
    }
    if (temp_crit_c != 0) {
        s.temp_crit_mc = (s32)(min_t(u32, temp_crit_c, (u32)(INT_MAX / 1000)) * 1000u);
        s.valid_mask |= NV_RS_HWMON_VALID_TEMP_CRIT;
    }
    nv_rs_hwmon_update_sample(gpu_id, &s);
}
