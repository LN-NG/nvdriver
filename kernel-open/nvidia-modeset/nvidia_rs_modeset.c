// SPDX-License-Identifier: MIT
/*
 * Clean-room Rust-backed nvidia_rs_modeset.ko kernel module.
 * Exposes /dev/nvidia-rs-modeset (and /dev/nvidia-modeset when available) and
 * queries nvidia_rs.ko's exported modeset RM ops interface
 * (nv_rs_modeset_get_rm_ops) to complete 5-module parity with stock 580.178.04.
 */
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/ioctl.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/poll.h>
#include <linux/slab.h>
#include <linux/uaccess.h>

extern u32 nv_rs_modeset_get_rm_ops(void *rm_ops);
extern u32 nv_rs_nvkms_param_size_580(u32 cmd);
extern int nv_rs_nvkms_validate_alloc_device(u64 address, u32 size, u32 rm_device_id,
                                             u32 mig_device);
extern int nv_rs_nvkms_validate_event_interest(u64 address, u32 size, u32 mask);
extern int nv_rs_nvkms_validate_alloc_swap_group(u64 address, u32 size, const u32 *head_masks);
extern int nv_rs_nvkms_validate_free_device(u64 address, u32 size, u32 device_handle);
extern int nv_rs_nvkms_validate_query_disp(u64 address, u32 size, u8 device_exists,
                                           u32 disp_handle, u32 num_disps);
extern int nv_rs_nvkms_validate_query_framelock(u64 address, u32 size, u32 framelock_handle,
                                                u32 num_framelocks);
extern int nv_rs_nvkms_validate_get_next_event(u64 address, u32 size);
extern int nv_rs_nvkms_validate_free_swap_group(u64 address, u32 size, u32 device_handle,
                                                u32 swap_group_handle);
extern int nv_rs_nvkms_ownership_grab(u32 rm_device_id, u64 file_id, u32 device_handle);
extern int nv_rs_nvkms_ownership_release(u32 rm_device_id, u64 file_id, u32 device_handle);
extern u8 nv_rs_nvkms_ownership_is_owner(u32 rm_device_id, u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_ownership_release_device(u64 file_id, u32 device_handle);
extern void nv_rs_nvkms_ownership_release_file(u64 file_id);
extern int nv_rs_nvkms_validate_fbcon_disabled_userspace(u64 address, u32 size, u8 device_exists);

/* Exact NvKmsIoctlParams UAPI from 580.178.04 nvkms-ioctl.h. */
struct nv_rs_kms_ioctl_params {
    u32 cmd;
    u32 size;
    u64 address;
};

#define NV_RS_KMS_IOCTL_MAGIC 'm'
#define NV_RS_KMS_IOCTL_CMD   0
#define NV_RS_KMS_IOCTL_IOWR \
    _IOWR(NV_RS_KMS_IOCTL_MAGIC, NV_RS_KMS_IOCTL_CMD, struct nv_rs_kms_ioctl_params)

/*
 * Exact NvKmsIoctlCommand values verified directly from stock 580.178.04
 * nvidia-modeset.ko nvKmsIoctl dispatch table (.rodata+0x25ee0, 66 entries,
 * which retains NVKMS_IOCTL_CHECK_LUT_NOTIFIER at index 13).
 */
#define NV_RS_KMS_CMD_ALLOC_DEVICE                 0u
#define NV_RS_KMS_CMD_FREE_DEVICE                  1u
#define NV_RS_KMS_CMD_QUERY_DISP                   2u
#define NV_RS_KMS_CMD_CHECK_LUT_NOTIFIER           13u
#define NV_RS_KMS_CMD_REGISTER_SURFACE             17u
#define NV_RS_KMS_CMD_UNREGISTER_SURFACE           18u
#define NV_RS_KMS_CMD_QUERY_FRAMELOCK              28u
#define NV_RS_KMS_CMD_GET_NEXT_EVENT               32u
#define NV_RS_KMS_CMD_DECLARE_EVENT_INTEREST       33u
#define NV_RS_KMS_CMD_CLEAR_UNICAST_EVENT          34u
#define NV_RS_KMS_CMD_GRAB_OWNERSHIP               38u
#define NV_RS_KMS_CMD_RELEASE_OWNERSHIP            39u
#define NV_RS_KMS_CMD_ALLOC_SWAP_GROUP             46u
#define NV_RS_KMS_CMD_FREE_SWAP_GROUP              47u
#define NV_RS_KMS_CMD_FRAMEBUFFER_CONSOLE_DISABLED 65u
#define NV_RS_KMS_CMD_MAX                          66u
#define NV_RS_KMS_VERSION_LEN                      32u
#define NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET        624u
#define NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS      0u
#define NV_RS_KMS_MAX_DEVICES_PER_FILE             16u
#define NV_RS_KMS_MAX_RM_DEVICES                   32u
#define NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE         16u
#define NV_RS_KMS_REGISTER_SURFACE_SIZE            152u
#define NV_RS_KMS_GET_NEXT_EVENT_SIZE              48u
#define NV_RS_KMS_GET_NEXT_EVENT_REPLY_OFFSET      8u
#define NV_RS_KMS_GET_NEXT_EVENT_REPLY_SIZE        40u
#define NV_RS_KMS_SIMPLE_8B_SIZE                   8u
#define NV_RS_KMS_ALLOC_SWAP_GROUP_SIZE            40u
#define NV_RS_KMS_ALLOC_SWAP_GROUP_REPLY_OFFSET    36u
#define NV_RS_KMS_FREE_SWAP_GROUP_SIZE             12u
#define NV_RS_KMS_FREE_SWAP_GROUP_REPLY_OFFSET     8u

/*
 * Exact 580.178.04 sizeof(struct NvKms*Params) table lives in Rust
 * (nv_rs_core::nvkms::NVKMS_PARAM_SIZES_580) and is queried via
 * nv_rs_nvkms_param_size_580().
 */

struct nv_rs_kms_alloc_device_req_head {
    char version_string[NV_RS_KMS_VERSION_LEN];
    u32 rm_device_id;
    u32 mig_device;
};

struct nv_rs_kms_alloc_device_reply_head {
    u32 status;
    u32 device_handle;
    u32 subdevice_mask;
    u32 num_heads;
    u32 num_disps;
    u32 disp_handles[8];
};

struct nv_rs_kms_free_device_req {
    u32 device_handle;
};

struct nv_rs_kms_device_slot {
    bool in_use;
    bool has_ownership;
    u32 handle;
    u32 rm_device_id;
    u32 mig_device;
};

struct nv_rs_kms_swap_group_slot {
    bool in_use;
    u32 device_handle;
    u32 swap_group_handle;
};

struct nv_rs_modeset_file {
    struct mutex lock;
    u32 next_handle;
    u32 next_swap_group_handle;
    u32 event_interest_mask;
    bool unicast_event_pending;
    struct nv_rs_kms_device_slot devices[NV_RS_KMS_MAX_DEVICES_PER_FILE];
    struct nv_rs_kms_swap_group_slot swap_groups[NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE];
};

/*
 * Module-wide exclusive display-ownership lock guarding Rust's OwnershipTable.
 * Lock ordering: always acquire nv_rs_modeset_owner_lock before f->lock.
 */
static DEFINE_MUTEX(nv_rs_modeset_owner_lock);

static const struct file_operations nv_rs_modeset_fops;

static void nv_rs_modeset_release_owner_locked(struct nv_rs_modeset_file *f,
                                               u32 device_handle,
                                               bool all_for_file)
{
    u64 file_id = (u64)(uintptr_t)f;

    if (all_for_file)
        nv_rs_nvkms_ownership_release_file(file_id);
    else
        nv_rs_nvkms_ownership_release_device(file_id, device_handle);
}

static bool nv_rs_modeset_is_owner_locked(const struct nv_rs_modeset_file *f,
                                          const struct nv_rs_kms_device_slot *dev)
{
    if (!dev)
        return false;
    return nv_rs_nvkms_ownership_is_owner(dev->rm_device_id,
                                          (u64)(uintptr_t)f,
                                          dev->handle) != 0;
}

static void nv_rs_modeset_clear_swap_groups_locked(struct nv_rs_modeset_file *f,
                                                   u32 device_handle)
{
    u32 j;

    for (j = 0; j < NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE; j++) {
        if (f->swap_groups[j].in_use &&
            f->swap_groups[j].device_handle == device_handle) {
            f->swap_groups[j].in_use = false;
            f->swap_groups[j].device_handle = 0;
            f->swap_groups[j].swap_group_handle = 0;
        }
    }
}

static int nv_rs_modeset_open(struct inode *inode, struct file *file)
{
    struct nv_rs_modeset_file *f;

    (void)inode;
    f = kzalloc(sizeof(*f), GFP_KERNEL);
    if (!f)
        return -ENOMEM;
    mutex_init(&f->lock);
    f->next_handle = 1;
    f->next_swap_group_handle = 1;
    file->private_data = f;
    return 0;
}

static int nv_rs_modeset_release(struct inode *inode, struct file *file)
{
    struct nv_rs_modeset_file *f = file->private_data;

    (void)inode;
    if (f) {
        mutex_lock(&nv_rs_modeset_owner_lock);
        nv_rs_modeset_release_owner_locked(f, 0, true);
        mutex_unlock(&nv_rs_modeset_owner_lock);
    }
    file->private_data = NULL;
    kfree(f);
    return 0;
}

static long nv_rs_modeset_alloc_device(struct nv_rs_modeset_file *f,
                                       const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_alloc_device_req_head req;
    struct nv_rs_kms_alloc_device_reply_head head;
    struct nv_rs_kms_device_slot *slot = NULL;
    size_t reply_len;
    u8 *zeros;
    u32 i;
    u32 handle = 0;

    if (!p->address || p->size < NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET + sizeof(head))
        return -EINVAL;
    if (p->size > 65536u || p->address > U64_MAX - p->size)
        return -EINVAL;
    if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
        return -EFAULT;
    {
        int rc = nv_rs_nvkms_validate_alloc_device(p->address, p->size,
                                                   req.rm_device_id, req.mig_device);
        if (rc)
            return rc;
    }

    mutex_lock(&f->lock);
    for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
        if (!f->devices[i].in_use) {
            slot = &f->devices[i];
            break;
        }
    }
    if (!slot) {
        mutex_unlock(&f->lock);
        return -ENOSPC;
    }

    handle = f->next_handle++;
    if (handle == 0)
        handle = f->next_handle++;
    slot->in_use = true;
    slot->handle = handle;
    slot->rm_device_id = req.rm_device_id;
    slot->mig_device = req.mig_device;
    mutex_unlock(&f->lock);

    memset(&head, 0, sizeof(head));
    head.status = NV_RS_KMS_ALLOC_DEVICE_STATUS_SUCCESS;
    head.device_handle = handle;
    head.subdevice_mask = 1;
    head.num_heads = 0;
    head.num_disps = 0;

    reply_len = p->size - NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET;
    zeros = kzalloc(reply_len, GFP_KERNEL);
    if (!zeros) {
        mutex_lock(&nv_rs_modeset_owner_lock);
        mutex_lock(&f->lock);
        if (slot->in_use && slot->handle == handle) {
            nv_rs_modeset_release_owner_locked(f, handle, false);
            nv_rs_modeset_clear_swap_groups_locked(f, handle);
            slot->in_use = false;
            slot->has_ownership = false;
            slot->handle = 0;
        }
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -ENOMEM;
    }
    memcpy(zeros, &head, sizeof(head));
    if (copy_to_user((u8 __user *)(uintptr_t)p->address + NV_RS_KMS_ALLOC_DEVICE_REPLY_OFFSET,
                     zeros, reply_len)) {
        kfree(zeros);
        mutex_lock(&nv_rs_modeset_owner_lock);
        mutex_lock(&f->lock);
        if (slot->in_use && slot->handle == handle) {
            nv_rs_modeset_release_owner_locked(f, handle, false);
            nv_rs_modeset_clear_swap_groups_locked(f, handle);
            slot->in_use = false;
            slot->has_ownership = false;
            slot->handle = 0;
        }
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -EFAULT;
    }
    kfree(zeros);
    return 0;
}

static long nv_rs_modeset_free_device(struct nv_rs_modeset_file *f,
                                      const struct nv_rs_kms_ioctl_params *p)
{
    struct nv_rs_kms_free_device_req req;
    u32 i;
    bool found = false;

    if (!p->address || p->size < sizeof(req))
        return -EINVAL;
    if (copy_from_user(&req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
        return -EFAULT;
    {
        int rc = nv_rs_nvkms_validate_free_device(p->address, p->size, req.device_handle);
        if (rc)
            return rc;
    }

    mutex_lock(&nv_rs_modeset_owner_lock);
    mutex_lock(&f->lock);
    for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
        if (f->devices[i].in_use && f->devices[i].handle == req.device_handle) {
            f->devices[i].in_use = false;
            f->devices[i].has_ownership = false;
            f->devices[i].handle = 0;
            f->devices[i].rm_device_id = 0;
            f->devices[i].mig_device = 0;
            nv_rs_modeset_release_owner_locked(f, req.device_handle, false);
            nv_rs_modeset_clear_swap_groups_locked(f, req.device_handle);
            found = true;
            break;
        }
    }
    mutex_unlock(&f->lock);
    mutex_unlock(&nv_rs_modeset_owner_lock);
    return found ? 0 : -EINVAL;
}

static struct nv_rs_kms_device_slot *
nv_rs_modeset_find_device_locked(struct nv_rs_modeset_file *f, u32 handle)
{
    u32 i;

    if (handle == 0)
        return NULL;
    for (i = 0; i < NV_RS_KMS_MAX_DEVICES_PER_FILE; i++) {
        if (f->devices[i].in_use && f->devices[i].handle == handle)
            return &f->devices[i];
    }
    return NULL;
}

static long nv_rs_modeset_register_surface(struct nv_rs_modeset_file *f,
                                           const struct nv_rs_kms_ioctl_params *p)
{
    u32 device_handle = 0;

    if (!p->address || p->size != NV_RS_KMS_REGISTER_SURFACE_SIZE)
        return -EINVAL;
    if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
                       sizeof(device_handle)))
        return -EFAULT;

    mutex_lock(&f->lock);
    if (!nv_rs_modeset_find_device_locked(f, device_handle)) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    mutex_unlock(&f->lock);

    /*
     * Stock nvKmsRegisterSurface requires useFd == TRUE for userspace and
     * imports/retains the backing RM memory object. Return -EOPNOTSUPP until
     * the backing surface fd import path is implemented rather than fabricating
     * an unbacked handle.
     */
    return -EOPNOTSUPP;
}

static long nv_rs_modeset_query_disp(struct nv_rs_modeset_file *f,
                                     const struct nv_rs_kms_ioctl_params *p)
{
    u32 req[2] = { 0, 0 }; /* deviceHandle, dispHandle */
    bool exists;

    if (!p->address || p->size != 172u)
        return -EINVAL;
    if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
        return -EFAULT;
    mutex_lock(&f->lock);
    exists = nv_rs_modeset_find_device_locked(f, req[0]) != NULL;
    mutex_unlock(&f->lock);
    /* Headless device (numDisps == 0): validate & reject unknown dispHandle cleanly. */
    return nv_rs_nvkms_validate_query_disp(p->address, p->size, exists ? 1 : 0, req[1], 0);
}

static long nv_rs_modeset_query_framelock(const struct nv_rs_kms_ioctl_params *p)
{
    u32 fl_handle = 0;

    if (!p->address || p->size != 20u)
        return -EINVAL;
    if (copy_from_user(&fl_handle, (const void __user *)(uintptr_t)p->address, sizeof(fl_handle)))
        return -EFAULT;
    /* No Quadro Sync / framelock boards attached (numFrameLocks == 0). */
    return nv_rs_nvkms_validate_query_framelock(p->address, p->size, fl_handle, 0);
}

static long nv_rs_modeset_get_next_event(const struct nv_rs_kms_ioctl_params *p)
{
    u8 zeros[NV_RS_KMS_GET_NEXT_EVENT_REPLY_SIZE];
    int rc = nv_rs_nvkms_validate_get_next_event(p->address, p->size);

    if (rc)
        return rc;
    memset(zeros, 0, sizeof(zeros));
    /* valid = 0 (FALSE): no pending NVKMS events. */
    if (copy_to_user((u8 __user *)(uintptr_t)p->address +
                         NV_RS_KMS_GET_NEXT_EVENT_REPLY_OFFSET,
                     zeros, sizeof(zeros)))
        return -EFAULT;
    return 0;
}

static long nv_rs_modeset_declare_event_interest(struct nv_rs_modeset_file *f,
                                                 const struct nv_rs_kms_ioctl_params *p)
{
    u32 mask = 0;
    u32 zero = 0;

    if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
        return -EINVAL;
    if (copy_from_user(&mask, (const void __user *)(uintptr_t)p->address, sizeof(mask)))
        return -EFAULT;
    {
        int rc = nv_rs_nvkms_validate_event_interest(p->address, p->size, mask);
        if (rc)
            return rc;
    }
    mutex_lock(&f->lock);
    f->event_interest_mask = 0;
    mutex_unlock(&f->lock);
    if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
        return -EFAULT;
    return 0;
}

static long nv_rs_modeset_clear_unicast_event(const struct nv_rs_kms_ioctl_params *p)
{
    s32 event_fd = -1;
    struct file *filp;

    if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
        return -EINVAL;
    if (copy_from_user(&event_fd, (const void __user *)(uintptr_t)p->address,
                       sizeof(event_fd)))
        return -EFAULT;
    if (event_fd < 0)
        return -EBADF;
    filp = fget(event_fd);
    if (!filp)
        return -EBADF;
    if (filp->f_op != &nv_rs_modeset_fops || !filp->private_data) {
        fput(filp);
        return -EINVAL;
    }
    fput(filp);
    /*
     * Stock 580.178.04 requires NvKmsPerOpenTypeUnicastEvent; ordinary modeset
     * descriptors are not unicast-event descriptors. Return -EOPNOTSUPP until
     * unicast-event descriptor registration is implemented.
     */
    return -EOPNOTSUPP;
}

static long nv_rs_modeset_fbcon_disabled(struct nv_rs_modeset_file *f,
                                         const struct nv_rs_kms_ioctl_params *p)
{
    u32 device_handle = 0;
    bool exists;

    if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
        return -EINVAL;
    if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
                       sizeof(device_handle)))
        return -EFAULT;
    mutex_lock(&f->lock);
    exists = nv_rs_modeset_find_device_locked(f, device_handle) != NULL;
    mutex_unlock(&f->lock);
    return nv_rs_nvkms_validate_fbcon_disabled_userspace(p->address, p->size, exists ? 1 : 0);
}

static long nv_rs_modeset_ownership(struct nv_rs_modeset_file *f,
                                    const struct nv_rs_kms_ioctl_params *p,
                                    bool grab)
{
    u32 device_handle = 0;
    u32 zero = 0;
    struct nv_rs_kms_device_slot *dev;
    int rc;

    if (!p->address || p->size != NV_RS_KMS_SIMPLE_8B_SIZE)
        return -EINVAL;
    if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
                       sizeof(device_handle)))
        return -EFAULT;

    mutex_lock(&nv_rs_modeset_owner_lock);
    mutex_lock(&f->lock);
    dev = nv_rs_modeset_find_device_locked(f, device_handle);
    if (!dev) {
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -EINVAL;
    }

    if (grab) {
        rc = nv_rs_nvkms_ownership_grab(dev->rm_device_id, (u64)(uintptr_t)f, device_handle);
        if (rc == 0)
            dev->has_ownership = true;
    } else {
        rc = nv_rs_nvkms_ownership_release(dev->rm_device_id, (u64)(uintptr_t)f, device_handle);
        if (rc == 0) {
            /* Stock ownership release frees swap groups allocated on this device. */
            nv_rs_modeset_clear_swap_groups_locked(f, device_handle);
            dev->has_ownership = false;
        }
    }
    mutex_unlock(&f->lock);
    mutex_unlock(&nv_rs_modeset_owner_lock);
    if (rc)
        return rc;

    if (copy_to_user((u8 __user *)(uintptr_t)p->address + 4u, &zero, sizeof(zero)))
        return -EFAULT;
    return 0;
}

static long nv_rs_modeset_alloc_swap_group(struct nv_rs_modeset_file *f,
                                           const struct nv_rs_kms_ioctl_params *p)
{
    u32 req[9] = { 0 }; /* deviceHandle + headMask[8] (36 bytes) */
    u32 sg_handle = 0;
    u32 i;
    struct nv_rs_kms_device_slot *dev;
    struct nv_rs_kms_swap_group_slot *slot = NULL;

    /* 580.178.04 NvKmsAllocSwapGroupParams: 40 bytes (deviceHandle + headMask[8] + reply). */
    if (!p->address || p->size != NV_RS_KMS_ALLOC_SWAP_GROUP_SIZE)
        return -EINVAL;
    if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
        return -EFAULT;
    {
        int rc = nv_rs_nvkms_validate_alloc_swap_group(p->address, p->size, &req[1]);
        if (rc)
            return rc;
    }

    mutex_lock(&nv_rs_modeset_owner_lock);
    mutex_lock(&f->lock);
    dev = nv_rs_modeset_find_device_locked(f, req[0]);
    if (!dev) {
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -EINVAL;
    }
    if (!nv_rs_modeset_is_owner_locked(f, dev)) {
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -EPERM;
    }
    for (i = 0; i < NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE; i++) {
        if (!f->swap_groups[i].in_use) {
            slot = &f->swap_groups[i];
            break;
        }
    }
    if (!slot) {
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -ENOSPC;
    }
    sg_handle = f->next_swap_group_handle++;
    if (f->next_swap_group_handle == 0)
        f->next_swap_group_handle = 1;
    slot->in_use = true;
    slot->device_handle = req[0];
    slot->swap_group_handle = sg_handle;
    mutex_unlock(&f->lock);
    mutex_unlock(&nv_rs_modeset_owner_lock);

    if (copy_to_user((u8 __user *)(uintptr_t)p->address +
                         NV_RS_KMS_ALLOC_SWAP_GROUP_REPLY_OFFSET,
                     &sg_handle, sizeof(sg_handle))) {
        mutex_lock(&f->lock);
        if (slot->in_use && slot->swap_group_handle == sg_handle)
            slot->in_use = false;
        mutex_unlock(&f->lock);
        return -EFAULT;
    }
    return 0;
}

static long nv_rs_modeset_free_swap_group(struct nv_rs_modeset_file *f,
                                          const struct nv_rs_kms_ioctl_params *p)
{
    u32 req[2] = { 0, 0 };
    u32 zero = 0;
    u32 i;
    bool found = false;
    struct nv_rs_kms_device_slot *dev;

    if (!p->address || p->size != NV_RS_KMS_FREE_SWAP_GROUP_SIZE)
        return -EINVAL;
    if (copy_from_user(req, (const void __user *)(uintptr_t)p->address, sizeof(req)))
        return -EFAULT;
    {
        int rc = nv_rs_nvkms_validate_free_swap_group(p->address, p->size, req[0], req[1]);
        if (rc)
            return rc;
    }

    mutex_lock(&nv_rs_modeset_owner_lock);
    mutex_lock(&f->lock);
    dev = nv_rs_modeset_find_device_locked(f, req[0]);
    if (!dev) {
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -EINVAL;
    }
    if (!nv_rs_modeset_is_owner_locked(f, dev)) {
        mutex_unlock(&f->lock);
        mutex_unlock(&nv_rs_modeset_owner_lock);
        return -EPERM;
    }
    for (i = 0; i < NV_RS_KMS_MAX_SWAP_GROUPS_PER_FILE; i++) {
        if (f->swap_groups[i].in_use &&
            f->swap_groups[i].device_handle == req[0] &&
            f->swap_groups[i].swap_group_handle == req[1]) {
            f->swap_groups[i].in_use = false;
            f->swap_groups[i].device_handle = 0;
            f->swap_groups[i].swap_group_handle = 0;
            found = true;
            break;
        }
    }
    mutex_unlock(&f->lock);
    mutex_unlock(&nv_rs_modeset_owner_lock);
    if (!found)
        return -EINVAL;
    if (copy_to_user((u8 __user *)(uintptr_t)p->address +
                         NV_RS_KMS_FREE_SWAP_GROUP_REPLY_OFFSET,
                     &zero, sizeof(zero)))
        return -EFAULT;
    return 0;
}

static long nv_rs_modeset_headless_disp_cmd(struct nv_rs_modeset_file *f,
                                            const struct nv_rs_kms_ioctl_params *p)
{
    u32 expected;
    u32 device_handle = 0;

    expected = nv_rs_nvkms_param_size_580(p->cmd);
    if (expected == 0 || !p->address || p->size != expected)
        return -EINVAL;
    if (copy_from_user(&device_handle, (const void __user *)(uintptr_t)p->address,
                       sizeof(device_handle)))
        return -EFAULT;
    mutex_lock(&f->lock);
    if (!nv_rs_modeset_find_device_locked(f, device_handle)) {
        mutex_unlock(&f->lock);
        return -EINVAL;
    }
    mutex_unlock(&f->lock);
    /* Headless device (numDisps == 0): no physical disp/connector/dpy handles exist. */
    return -EOPNOTSUPP;
}

static long nv_rs_modeset_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
    struct nv_rs_modeset_file *f = file->private_data;
    struct nv_rs_kms_ioctl_params p;

    if (!f)
        return -EINVAL;
    if (cmd != NV_RS_KMS_IOCTL_IOWR)
        return -ENOTTY;
    if (copy_from_user(&p, (void __user *)arg, sizeof(p)))
        return -EFAULT;

    pr_debug("nvidia_rs_modeset: nvkms ioctl cmd=%u size=%u\n", p.cmd, p.size);
    switch (p.cmd) {
    case NV_RS_KMS_CMD_ALLOC_DEVICE:
        return nv_rs_modeset_alloc_device(f, &p);
    case NV_RS_KMS_CMD_FREE_DEVICE:
        return nv_rs_modeset_free_device(f, &p);
    case NV_RS_KMS_CMD_QUERY_DISP:
        return nv_rs_modeset_query_disp(f, &p);
    case NV_RS_KMS_CMD_QUERY_FRAMELOCK:
        return nv_rs_modeset_query_framelock(&p);
    case NV_RS_KMS_CMD_REGISTER_SURFACE:
        return nv_rs_modeset_register_surface(f, &p);
    case NV_RS_KMS_CMD_GET_NEXT_EVENT:
        return nv_rs_modeset_get_next_event(&p);
    case NV_RS_KMS_CMD_DECLARE_EVENT_INTEREST:
        return nv_rs_modeset_declare_event_interest(f, &p);
    case NV_RS_KMS_CMD_CLEAR_UNICAST_EVENT:
        return nv_rs_modeset_clear_unicast_event(&p);
    case NV_RS_KMS_CMD_FRAMEBUFFER_CONSOLE_DISABLED:
        return nv_rs_modeset_fbcon_disabled(f, &p);
    case NV_RS_KMS_CMD_GRAB_OWNERSHIP:
        return nv_rs_modeset_ownership(f, &p, true);
    case NV_RS_KMS_CMD_RELEASE_OWNERSHIP:
        return nv_rs_modeset_ownership(f, &p, false);
    case NV_RS_KMS_CMD_ALLOC_SWAP_GROUP:
        return nv_rs_modeset_alloc_swap_group(f, &p);
    case NV_RS_KMS_CMD_FREE_SWAP_GROUP:
        return nv_rs_modeset_free_swap_group(f, &p);
    default:
        return nv_rs_modeset_headless_disp_cmd(f, &p);
    }
}

static __poll_t nv_rs_modeset_poll(struct file *file, poll_table *wait)
{
    struct nv_rs_modeset_file *f = file->private_data;
    __poll_t mask = 0;

    (void)wait;
    if (!f)
        return EPOLLERR;
    mutex_lock(&f->lock);
    if (f->unicast_event_pending)
        mask = EPOLLIN | EPOLLRDNORM;
    mutex_unlock(&f->lock);
    return mask;
}

static const struct file_operations nv_rs_modeset_fops = {
    .owner = THIS_MODULE,
    .open = nv_rs_modeset_open,
    .release = nv_rs_modeset_release,
    .poll = nv_rs_modeset_poll,
    .unlocked_ioctl = nv_rs_modeset_ioctl,
#ifdef CONFIG_COMPAT
    .compat_ioctl = compat_ptr_ioctl,
#endif
};

static struct miscdevice nv_rs_modeset_misc = {
    .minor = MISC_DYNAMIC_MINOR,
    .name = "nvidia-rs-modeset",
    .fops = &nv_rs_modeset_fops,
    .mode = 0666,
};

static struct miscdevice nv_rs_modeset_compat_misc = {
    .minor = MISC_DYNAMIC_MINOR,
    .name = "nvidia-modeset",
    .fops = &nv_rs_modeset_fops,
    .mode = 0666,
};

static bool nv_rs_modeset_compat_registered;

static int __init nv_rs_modeset_init(void)
{
    int ret;
    u8 ops_buf[256] = { 0 };
    u32 st = nv_rs_modeset_get_rm_ops(ops_buf);

    if (st != 0)
        pr_warn("nvidia_rs_modeset: nv_rs_modeset_get_rm_ops returned 0x%x\n", st);
    ret = misc_register(&nv_rs_modeset_misc);
    if (ret)
        return ret;
    if (misc_register(&nv_rs_modeset_compat_misc) == 0)
        nv_rs_modeset_compat_registered = true;
    pr_info("nvidia_rs_modeset: registered /dev/nvidia-rs-modeset%s\n",
            nv_rs_modeset_compat_registered ? " and /dev/nvidia-modeset" : "");
    return 0;
}

static void __exit nv_rs_modeset_exit(void)
{
    if (nv_rs_modeset_compat_registered) {
        misc_deregister(&nv_rs_modeset_compat_misc);
        nv_rs_modeset_compat_registered = false;
    }
    misc_deregister(&nv_rs_modeset_misc);
    pr_info("nvidia_rs_modeset: unloaded\n");
}

module_init(nv_rs_modeset_init);
module_exit(nv_rs_modeset_exit);

MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver clean-room Rust modeset bridge module");
MODULE_VERSION("0.1");
