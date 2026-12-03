// SPDX-License-Identifier: MIT
/*
 * Standalone Linux DRM KMS/GEM/PRIME/Syncobj module for QuixiAI/nvdriver (nvidia_rs_drm.ko).
 *
 * Exposes mainline DRM GEM + PRIME dma-buf + Syncobj/Timeline + Atomic KMS (modeset=1)
 * and core DRM_IOCTL_NVIDIA_* ioctls matching stock 580.178.04 nvidia-drm-drv.c:1754-1837.
 * Binds to real NVIDIA PCI GPUs when present (falling back to a platform device on headless/VM).
 */
#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/dma-buf.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pci.h>
#include <linux/platform_device.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/version.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_gem.h>
#include <drm/drm_ioctl.h>
#include <drm/drm_mode_config.h>
#include <drm/drm_prime.h>

extern int nv_rs_drm_validate_gem_alloc_nvkms(u8 modeset_enabled, u16 pad0, u32 pad1,
                                              u64 memory_size, u64 page_size,
                                              u64 *out_aligned_size);
extern int nv_rs_drm_validate_gem_import_userspace(u64 address, u64 size, u64 page_size,
                                                   u64 *out_pages_count);

static bool modeset = true;
module_param(modeset, bool, 0444);
MODULE_PARM_DESC(modeset, "Enable atomic kernel modesetting (default 1)");

static bool fbdev;
module_param(fbdev, bool, 0444);
MODULE_PARM_DESC(fbdev, "Enable DRM fbdev emulation (default 0)");

/* Exact DRM_IOCTL_NVIDIA_* command numbers & UAPI structs (580.178.04 nvidia-drm-ioctl.h). */
#define DRM_NVIDIA_GET_CRTC_CRC32                   0x00
#define DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY          0x01
#define DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY      0x02
#define DRM_NVIDIA_GET_DEV_INFO                     0x03
#define DRM_NVIDIA_FENCE_SUPPORTED                  0x04
#define DRM_NVIDIA_PRIME_FENCE_CONTEXT_CREATE       0x05
#define DRM_NVIDIA_GEM_PRIME_FENCE_ATTACH           0x06
#define DRM_NVIDIA_GET_CLIENT_CAPABILITY            0x08
#define DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY          0x09
#define DRM_NVIDIA_GEM_MAP_OFFSET                   0x0a
#define DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY           0x0b
#define DRM_NVIDIA_GET_CRTC_CRC32_V2                0x0c
#define DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY         0x0d
#define DRM_NVIDIA_GEM_IDENTIFY_OBJECT              0x0e
#define DRM_NVIDIA_DMABUF_SUPPORTED                 0x0f
#define DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID      0x10
#define DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID      0x11
#define DRM_NVIDIA_GRANT_PERMISSIONS                0x12
#define DRM_NVIDIA_REVOKE_PERMISSIONS               0x13
#define DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE         0x14
#define DRM_NVIDIA_SEMSURF_FENCE_CREATE             0x15
#define DRM_NVIDIA_SEMSURF_FENCE_WAIT               0x16
#define DRM_NVIDIA_SEMSURF_FENCE_ATTACH             0x17
#define DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID           0x18

#define NV_RS_DRM_MAX_GPUS                         32
#define NV_RS_DRM_MAX_GEM_ALLOC_BYTES              (4ULL * 1024ULL * 1024ULL * 1024ULL)

#define NV_RS_GEM_OBJECT_NVKMS_MEMORY              0u
#define NV_RS_GEM_OBJECT_DMABUF                    1u
#define NV_RS_GEM_OBJECT_USER_MEMORY               2u
#define NV_RS_GEM_OBJECT_SEMSURF                   3u
#define NV_RS_GEM_OBJECT_UNKNOWN                   0x7fffffffu
#define NV_RS_DRM_PERMISSIONS_TYPE_MODESET         2u
#define NV_RS_DRM_PERMISSIONS_TYPE_SUB_OWNER       3u

enum nv_rs_gem_kind {
    NV_RS_GEM_KIND_NVKMS_MEMORY = 0,
    NV_RS_GEM_KIND_USER_MEMORY = 1,
    NV_RS_GEM_KIND_DMABUF = 2,
};

struct nv_rs_drm_gem_object {
    struct drm_gem_object base;
    enum nv_rs_gem_kind kind;
    struct mutex pages_lock;
    /* USER_MEMORY (pinned) or NVKMS_MEMORY (drm_gem_get_pages) backing pages */
    struct page **pages;
    unsigned long pages_count;
    struct mm_struct *pinned_mm;
    /* DMABUF imported scatter-gather table */
    struct sg_table *sgt;
    /* NVKMS_MEMORY metadata */
    u8 block_linear;
    u8 compressible;
    u32 alloc_flags;
};

static inline struct nv_rs_drm_gem_object *
to_nv_rs_gem(struct drm_gem_object *obj)
{
    return container_of(obj, struct nv_rs_drm_gem_object, base);
}

static void nv_rs_drm_gem_free_object(struct drm_gem_object *obj)
{
    struct nv_rs_drm_gem_object *nv_gem = to_nv_rs_gem(obj);

    if (nv_gem->kind == NV_RS_GEM_KIND_USER_MEMORY && nv_gem->pages) {
        unpin_user_pages(nv_gem->pages, nv_gem->pages_count);
        kvfree(nv_gem->pages);
        nv_gem->pages = NULL;
        if (nv_gem->pinned_mm) {
            atomic64_sub(nv_gem->pages_count, &nv_gem->pinned_mm->pinned_vm);
            mmdrop(nv_gem->pinned_mm);
            nv_gem->pinned_mm = NULL;
        }
        nv_gem->pages_count = 0;
    } else if (nv_gem->kind == NV_RS_GEM_KIND_NVKMS_MEMORY && nv_gem->pages) {
        drm_gem_put_pages(&nv_gem->base, nv_gem->pages, true, true);
        nv_gem->pages = NULL;
        nv_gem->pages_count = 0;
    } else if (nv_gem->kind == NV_RS_GEM_KIND_DMABUF && nv_gem->sgt) {
        drm_prime_gem_destroy(&nv_gem->base, nv_gem->sgt);
        nv_gem->sgt = NULL;
    }
    mutex_destroy(&nv_gem->pages_lock);
    drm_gem_object_release(&nv_gem->base);
    kfree(nv_gem);
}

static struct sg_table *nv_rs_drm_gem_get_sg_table(struct drm_gem_object *obj)
{
    struct nv_rs_drm_gem_object *nv_gem = to_nv_rs_gem(obj);
    struct sg_table *sgt;

    if (nv_gem->kind == NV_RS_GEM_KIND_USER_MEMORY) {
        if (!nv_gem->pages || nv_gem->pages_count == 0)
            return ERR_PTR(-EINVAL);
        return drm_prime_pages_to_sg(obj->dev, nv_gem->pages, nv_gem->pages_count);
    }
    if (nv_gem->kind == NV_RS_GEM_KIND_NVKMS_MEMORY) {
        mutex_lock(&nv_gem->pages_lock);
        if (!nv_gem->pages) {
            struct page **pages = drm_gem_get_pages(obj);
            if (IS_ERR(pages)) {
                mutex_unlock(&nv_gem->pages_lock);
                return ERR_CAST(pages);
            }
            nv_gem->pages = pages;
            nv_gem->pages_count = obj->size >> PAGE_SHIFT;
        }
        sgt = drm_prime_pages_to_sg(obj->dev, nv_gem->pages, nv_gem->pages_count);
        mutex_unlock(&nv_gem->pages_lock);
        return sgt;
    }
    return ERR_PTR(-ENOSYS);
}

static const struct vm_operations_struct nv_rs_drm_gem_vm_ops = {
    .open = drm_gem_vm_open,
    .close = drm_gem_vm_close,
};

static inline void nv_rs_drm_vm_flags_set(struct vm_area_struct *vma, vm_flags_t flags)
{
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_set_word(&vma->flags, flags);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_set(vma, flags);
#elif defined(RHEL_RELEASE_CODE) && defined(RHEL_RELEASE_VERSION)
#if RHEL_RELEASE_CODE >= RHEL_RELEASE_VERSION(9, 3)
    vm_flags_set(vma, flags);
#else
    vma->vm_flags |= flags;
#endif
#else
    vma->vm_flags |= flags;
#endif
}

static inline void nv_rs_drm_vm_flags_clear(struct vm_area_struct *vma, vm_flags_t flags)
{
#if defined(NV_RS_HAVE_VMA_FLAGS_SET_WORD)
    vma_flags_clear_word(&vma->flags, flags);
#elif defined(NV_RS_HAVE_VM_FLAGS_SET) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
    vm_flags_clear(vma, flags);
#elif defined(RHEL_RELEASE_CODE) && defined(RHEL_RELEASE_VERSION)
#if RHEL_RELEASE_CODE >= RHEL_RELEASE_VERSION(9, 3)
    vm_flags_clear(vma, flags);
#else
    vma->vm_flags &= ~flags;
#endif
#else
    vma->vm_flags &= ~flags;
#endif
}

static int nv_rs_drm_gem_mmap(struct drm_gem_object *obj, struct vm_area_struct *vma)
{
    struct nv_rs_drm_gem_object *nv_gem = to_nv_rs_gem(obj);
    unsigned long req_len = vma->vm_end - vma->vm_start;

    if (req_len == 0 || req_len > obj->size)
        return -EINVAL;

    if (nv_gem->kind == NV_RS_GEM_KIND_USER_MEMORY) {
        unsigned long npages = req_len >> PAGE_SHIFT;
        unsigned long pgoff = vma->vm_pgoff - drm_vma_node_start(&obj->vma_node);
        unsigned long i;

        if (!nv_gem->pages || pgoff > nv_gem->pages_count ||
            npages > nv_gem->pages_count - pgoff)
            return -EINVAL;
        vma->vm_ops = &nv_rs_drm_gem_vm_ops;
        nv_rs_drm_vm_flags_clear(vma, VM_PFNMAP);
        nv_rs_drm_vm_flags_set(vma, VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTDUMP);
        for (i = 0; i < npages; i++) {
            int ret = vm_insert_page(vma, vma->vm_start + (i << PAGE_SHIFT),
                                     nv_gem->pages[pgoff + i]);
            if (ret)
                return ret;
        }
        return 0;
    }

    if (nv_gem->kind == NV_RS_GEM_KIND_NVKMS_MEMORY) {
        unsigned long npages = req_len >> PAGE_SHIFT;
        unsigned long pgoff = vma->vm_pgoff - drm_vma_node_start(&obj->vma_node);
        unsigned long i;
        int ret = 0;

        mutex_lock(&nv_gem->pages_lock);
        if (!nv_gem->pages) {
            struct page **pages = drm_gem_get_pages(obj);
            if (IS_ERR(pages)) {
                mutex_unlock(&nv_gem->pages_lock);
                return PTR_ERR(pages);
            }
            nv_gem->pages = pages;
            nv_gem->pages_count = obj->size >> PAGE_SHIFT;
        }
        if (pgoff > nv_gem->pages_count || npages > nv_gem->pages_count - pgoff) {
            mutex_unlock(&nv_gem->pages_lock);
            return -EINVAL;
        }
        vma->vm_ops = &nv_rs_drm_gem_vm_ops;
        nv_rs_drm_vm_flags_clear(vma, VM_PFNMAP);
        nv_rs_drm_vm_flags_set(vma, VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTDUMP);
        for (i = 0; i < npages; i++) {
            ret = vm_insert_page(vma, vma->vm_start + (i << PAGE_SHIFT),
                                 nv_gem->pages[pgoff + i]);
            if (ret)
                break;
        }
        mutex_unlock(&nv_gem->pages_lock);
        return ret;
    }

    if (nv_gem->kind == NV_RS_GEM_KIND_DMABUF) {
        int ret;

        if (!obj->import_attach || !obj->import_attach->dmabuf)
            return -EINVAL;
        vma->vm_pgoff -= drm_vma_node_start(&obj->vma_node);
        ret = dma_buf_mmap(obj->import_attach->dmabuf, vma, vma->vm_pgoff);
        if (ret == 0) {
            /*
             * dma_buf_mmap() replaces vma->vm_file and vma->vm_ops with the
             * exporter's file/ops, so drm_gem_vm_close() will not run on
             * munmap; release the GEM reference acquired by drm_gem_mmap_obj().
             */
            drm_gem_object_put(obj);
        }
        return ret;
    }

    return -EOPNOTSUPP;
}

static const struct drm_gem_object_funcs nv_rs_drm_gem_funcs = {
    .free = nv_rs_drm_gem_free_object,
    .get_sg_table = nv_rs_drm_gem_get_sg_table,
    .mmap = nv_rs_drm_gem_mmap,
    .vm_ops = &nv_rs_drm_gem_vm_ops,
};

static struct drm_gem_object *
nv_rs_drm_prime_import_sg_table(struct drm_device *dev,
                                struct dma_buf_attachment *attach,
                                struct sg_table *sgt)
{
    struct nv_rs_drm_gem_object *nv_gem;
    size_t size = attach->dmabuf->size;

    if (size == 0 || (size & (PAGE_SIZE - 1)) != 0)
        return ERR_PTR(-EINVAL);
    nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
    if (!nv_gem)
        return ERR_PTR(-ENOMEM);
    mutex_init(&nv_gem->pages_lock);
    nv_gem->kind = NV_RS_GEM_KIND_DMABUF;
    nv_gem->sgt = sgt;
    nv_gem->base.funcs = &nv_rs_drm_gem_funcs;
    drm_gem_private_object_init(dev, &nv_gem->base, size);
    return &nv_gem->base;
}

struct drm_nvidia_gem_import_nvkms_memory_params {
    u64 mem_size;
    u64 nvkms_params_ptr;
    u64 nvkms_params_size;
    u32 handle;
    u32 pad;
};

struct drm_nvidia_gem_import_userspace_memory_params {
    u64 size;
    u64 address;
    u32 handle;
};

struct drm_nvidia_prime_fence_context_create_params {
    u32 handle;
    u32 index;
    u64 size;
    u64 import_mem_nvkms_params_ptr;
    u64 import_mem_nvkms_params_size;
    u64 event_nvkms_params_ptr;
    u64 event_nvkms_params_size;
};

struct drm_nvidia_gem_prime_fence_attach_params {
    u32 handle;
    u32 fence_context_handle;
    u32 sem_thresh;
    u32 pad;
};

struct drm_nvidia_crtc_crc32 {
    u32 value;
    u8 supported;
    u8 pad0;
    u16 pad1;
};

struct drm_nvidia_crtc_crc32_v2_out {
    struct drm_nvidia_crtc_crc32 compositor_crc32;
    struct drm_nvidia_crtc_crc32 raster_generator_crc32;
    struct drm_nvidia_crtc_crc32 output_crc32;
};

struct drm_nvidia_get_crtc_crc32_params {
    u32 crtc_id;
    u32 crc32;
};

struct drm_nvidia_get_crtc_crc32_v2_params {
    u32 crtc_id;
    struct drm_nvidia_crtc_crc32_v2_out crc32;
};

struct drm_nvidia_gem_export_nvkms_memory_params {
    u32 handle;
    u32 pad;
    u64 nvkms_params_ptr;
    u64 nvkms_params_size;
};

struct drm_nvidia_gem_alloc_nvkms_memory_params {
    u32 handle;
    u8 block_linear;
    u8 compressible;
    u16 pad0;
    u64 memory_size;
    u32 flags;
    u32 pad1;
};

struct drm_nvidia_gem_export_dmabuf_memory_params {
    u32 handle;
    u32 pad;
    u64 nvkms_params_ptr;
    u64 nvkms_params_size;
};

struct drm_nvidia_gem_identify_object_params {
    u32 handle;
    u32 object_type;
};

struct drm_nvidia_get_dpy_id_for_connector_id_params {
    u32 connector_id;
    u32 dpy_id;
};

struct drm_nvidia_get_connector_id_for_dpy_id_params {
    u32 dpy_id;
    u32 connector_id;
};

struct drm_nvidia_grant_permissions_params {
    s32 fd;
    u32 dpy_id;
    u32 type;
};

struct drm_nvidia_revoke_permissions_params {
    u32 dpy_id;
    u32 type;
};

struct drm_nvidia_semsurf_fence_ctx_create_params {
    u64 index;
    u64 nvkms_params_ptr;
    u64 nvkms_params_size;
    u32 handle;
    u32 pad;
};

struct drm_nvidia_semsurf_fence_create_params {
    u32 fence_context_handle;
    u32 timeout_value_ms;
    u64 wait_value;
    s32 fd;
    u32 pad;
};

struct drm_nvidia_semsurf_fence_wait_params {
    u32 fence_context_handle;
    s32 fd;
    u64 pre_wait_value;
    u64 post_wait_value;
};

struct drm_nvidia_semsurf_fence_attach_params {
    u32 handle;
    u32 fence_context_handle;
    u32 timeout_value_ms;
    u32 shared;
    u64 wait_value;
};

struct drm_nvidia_gem_map_offset_params {
    u32 handle;
    u32 pad;
    u64 offset;
};

struct drm_nvidia_get_dev_info_params {
    u32 gpu_id;
    u32 mig_device;
    u32 primary_index;
    u32 supports_alloc;
    u32 generic_page_kind;
    u32 page_kind_generation;
    u32 sector_layout;
    u32 supports_sync_fd;
    u32 supports_semsurf;
};

struct drm_nvidia_get_client_capability_params {
    u64 capability;
    u64 value;
};

struct drm_nvidia_get_drm_file_unique_id_params {
    u64 id;
};

#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32 \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CRTC_CRC32, \
             struct drm_nvidia_get_crtc_crc32_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_NVKMS_MEMORY \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IMPORT_NVKMS_MEMORY, \
             struct drm_nvidia_gem_import_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IMPORT_USERSPACE_MEMORY, \
             struct drm_nvidia_gem_import_userspace_memory_params)
#define DRM_IOCTL_NVIDIA_GET_DEV_INFO \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DEV_INFO, \
             struct drm_nvidia_get_dev_info_params)
#define DRM_IOCTL_NVIDIA_FENCE_SUPPORTED \
    DRM_IO(DRM_COMMAND_BASE + DRM_NVIDIA_FENCE_SUPPORTED)
#define DRM_IOCTL_NVIDIA_PRIME_FENCE_CONTEXT_CREATE \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_PRIME_FENCE_CONTEXT_CREATE, \
             struct drm_nvidia_prime_fence_context_create_params)
#define DRM_IOCTL_NVIDIA_GEM_PRIME_FENCE_ATTACH \
    DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_PRIME_FENCE_ATTACH, \
            struct drm_nvidia_gem_prime_fence_attach_params)
#define DRM_IOCTL_NVIDIA_GET_CLIENT_CAPABILITY \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CLIENT_CAPABILITY, \
             struct drm_nvidia_get_client_capability_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_NVKMS_MEMORY \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_EXPORT_NVKMS_MEMORY, \
             struct drm_nvidia_gem_export_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_MAP_OFFSET \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_MAP_OFFSET, \
             struct drm_nvidia_gem_map_offset_params)
#define DRM_IOCTL_NVIDIA_GEM_ALLOC_NVKMS_MEMORY \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_ALLOC_NVKMS_MEMORY, \
             struct drm_nvidia_gem_alloc_nvkms_memory_params)
#define DRM_IOCTL_NVIDIA_GET_CRTC_CRC32_V2 \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CRTC_CRC32_V2, \
             struct drm_nvidia_get_crtc_crc32_v2_params)
#define DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_EXPORT_DMABUF_MEMORY, \
             struct drm_nvidia_gem_export_dmabuf_memory_params)
#define DRM_IOCTL_NVIDIA_GEM_IDENTIFY_OBJECT \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GEM_IDENTIFY_OBJECT, \
             struct drm_nvidia_gem_identify_object_params)
#define DRM_IOCTL_NVIDIA_DMABUF_SUPPORTED \
    DRM_IO(DRM_COMMAND_BASE + DRM_NVIDIA_DMABUF_SUPPORTED)
#define DRM_IOCTL_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID, \
             struct drm_nvidia_get_dpy_id_for_connector_id_params)
#define DRM_IOCTL_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, \
             struct drm_nvidia_get_connector_id_for_dpy_id_params)
#define DRM_IOCTL_NVIDIA_GRANT_PERMISSIONS \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GRANT_PERMISSIONS, \
             struct drm_nvidia_grant_permissions_params)
#define DRM_IOCTL_NVIDIA_REVOKE_PERMISSIONS \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_REVOKE_PERMISSIONS, \
             struct drm_nvidia_revoke_permissions_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CTX_CREATE \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_CTX_CREATE, \
             struct drm_nvidia_semsurf_fence_ctx_create_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_CREATE \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_CREATE, \
             struct drm_nvidia_semsurf_fence_create_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_WAIT \
    DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_WAIT, \
            struct drm_nvidia_semsurf_fence_wait_params)
#define DRM_IOCTL_NVIDIA_SEMSURF_FENCE_ATTACH \
    DRM_IOW(DRM_COMMAND_BASE + DRM_NVIDIA_SEMSURF_FENCE_ATTACH, \
            struct drm_nvidia_semsurf_fence_attach_params)
#define DRM_IOCTL_NVIDIA_GET_DRM_FILE_UNIQUE_ID \
    DRM_IOWR(DRM_COMMAND_BASE + DRM_NVIDIA_GET_DRM_FILE_UNIQUE_ID, \
             struct drm_nvidia_get_drm_file_unique_id_params)

struct nv_rs_drm_slot {
    struct pci_dev *pci_dev;
    struct platform_device *pdev;
    struct drm_device *drm_dev;
    u32 gpu_id;
};

static atomic64_t nv_rs_drm_file_id_gen = ATOMIC64_INIT(1);
static struct nv_rs_drm_slot nv_rs_drm_slots[NV_RS_DRM_MAX_GPUS];
static unsigned int nv_rs_drm_slot_count;

static u32 nv_rs_drm_gpu_id_for_pci(const struct pci_dev *pdev)
{
    /* Match nv_rs_pci_gpu_id() in gpu_owner.c: (domain << 16) | (bus << 8) | slot. */
    return (((u32)pci_domain_nr(pdev->bus) & 0xffffu) << 16) |
           ((u32)pdev->bus->number << 8) |
           (u32)PCI_SLOT(pdev->devfn);
}

static bool nv_rs_drm_is_nvidia_gpu(const struct pci_dev *pdev)
{
    /* Match both VGA (0x0300) and headless/mining 3D controller (0x0302) GPUs,
     * skipping HDA audio (0x0403), USB-C (0x0c03), and non-GPU NVIDIA functions (#172). */
    u32 sub;

    if (!pdev || pdev->vendor != 0x10de || (pdev->class >> 16) != PCI_BASE_CLASS_DISPLAY)
        return false;
    sub = (pdev->class >> 8) & 0xff;
    return sub == 0x00 || sub == 0x02;
}

static int nv_rs_drm_get_dev_info(struct drm_device *dev, void *data,
                                  struct drm_file *file_priv)
{
    struct drm_nvidia_get_dev_info_params *params = data;
    struct nv_rs_drm_slot *slot = dev ? dev->dev_private : NULL;

    (void)file_priv;
    memset(params, 0, sizeof(*params));
    params->gpu_id = slot ? slot->gpu_id : 0;
    params->mig_device = 0;
    params->primary_index = dev && dev->primary ? (u32)dev->primary->index : 0;
    params->supports_alloc = modeset ? 1 : 0;
    params->supports_sync_fd = 1;
    params->supports_semsurf = 0;
    return 0;
}

static int nv_rs_drm_get_client_capability(struct drm_device *dev, void *data,
                                           struct drm_file *file_priv)
{
    struct drm_nvidia_get_client_capability_params *params = data;

    (void)dev;
    (void)file_priv;
    /* Advertise atomic + timeline syncobj capability support. */
    params->value = modeset ? 1 : 0;
    return 0;
}

static int nv_rs_drm_gem_map_offset(struct drm_device *dev, void *data,
                                    struct drm_file *file_priv)
{
    struct drm_nvidia_gem_map_offset_params *params = data;
    struct drm_gem_object *obj;
    int ret;

    (void)dev;
    obj = drm_gem_object_lookup(file_priv, params->handle);
    if (!obj)
        return -ENOENT;
    ret = drm_gem_create_mmap_offset(obj);
    if (!ret)
        params->offset = drm_vma_node_offset_addr(&obj->vma_node);
    drm_gem_object_put(obj);
    return ret;
}

static int nv_rs_drm_fence_supported(struct drm_device *dev, void *data,
                                     struct drm_file *file_priv)
{
    /* Hardware semaphore-threshold PRIME fence callbacks are not wired yet. */
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_dmabuf_supported(struct drm_device *dev, void *data,
                                      struct drm_file *file_priv)
{
    /*
     * Generic PRIME DMA-BUF import (.gem_prime_import_sg_table) is enabled, but
     * NVIDIA's DMABUF_SUPPORTED probe specifically gates NVKMS DMA-BUF export
     * (DRM_IOCTL_NVIDIA_GEM_EXPORT_DMABUF_MEMORY); keep it -EOPNOTSUPP until
     * NVKMS DMA-BUF conversion is wired.
     */
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_get_file_unique_id(struct drm_device *dev, void *data,
                                        struct drm_file *file_priv)
{
    struct drm_nvidia_get_drm_file_unique_id_params *params = data;
    void *cur = READ_ONCE(file_priv->driver_priv);

    (void)dev;
    if (!cur) {
        void *fresh = (void *)(uintptr_t)atomic64_inc_return(&nv_rs_drm_file_id_gen);
        void *prev = cmpxchg(&file_priv->driver_priv, NULL, fresh);

        cur = prev ? prev : fresh;
    }
    params->id = (u64)(uintptr_t)cur;
    return 0;
}

static int nv_rs_drm_gem_identify_object(struct drm_device *dev, void *data,
                                         struct drm_file *file_priv)
{
    struct drm_nvidia_gem_identify_object_params *params = data;
    struct drm_gem_object *obj;

    (void)dev;
    obj = drm_gem_object_lookup(file_priv, params->handle);
    if (!obj)
        return -ENOENT;
    if (obj->funcs == &nv_rs_drm_gem_funcs) {
        struct nv_rs_drm_gem_object *nv_gem = to_nv_rs_gem(obj);
        switch (nv_gem->kind) {
        case NV_RS_GEM_KIND_NVKMS_MEMORY:
            params->object_type = NV_RS_GEM_OBJECT_NVKMS_MEMORY;
            break;
        case NV_RS_GEM_KIND_USER_MEMORY:
            params->object_type = NV_RS_GEM_OBJECT_USER_MEMORY;
            break;
        case NV_RS_GEM_KIND_DMABUF:
            params->object_type = NV_RS_GEM_OBJECT_DMABUF;
            break;
        default:
            params->object_type = NV_RS_GEM_OBJECT_UNKNOWN;
            break;
        }
    } else {
        params->object_type = NV_RS_GEM_OBJECT_UNKNOWN;
    }
    drm_gem_object_put(obj);
    return 0;
}

static int nv_rs_drm_get_crtc_crc32(struct drm_device *dev, void *data,
                                    struct drm_file *file_priv)
{
    struct drm_nvidia_get_crtc_crc32_params *params = data;

    (void)dev;
    (void)file_priv;
    params->crc32 = 0;
    return -ENOENT;
}

static int nv_rs_drm_get_crtc_crc32_v2(struct drm_device *dev, void *data,
                                       struct drm_file *file_priv)
{
    struct drm_nvidia_get_crtc_crc32_v2_params *params = data;

    (void)dev;
    (void)file_priv;
    memset(&params->crc32, 0, sizeof(params->crc32));
    return -ENOENT;
}

static int nv_rs_drm_get_dpy_id_for_connector_id(struct drm_device *dev, void *data,
                                                 struct drm_file *file_priv)
{
    struct drm_nvidia_get_dpy_id_for_connector_id_params *params = data;

    (void)dev;
    (void)file_priv;
    params->dpy_id = 0;
    return -ENOENT;
}

static int nv_rs_drm_get_connector_id_for_dpy_id(struct drm_device *dev, void *data,
                                                 struct drm_file *file_priv)
{
    struct drm_nvidia_get_connector_id_for_dpy_id_params *params = data;

    (void)dev;
    (void)file_priv;
    params->connector_id = 0;
    return -ENOENT;
}

static int nv_rs_drm_grant_permissions(struct drm_device *dev, void *data,
                                       struct drm_file *file_priv)
{
    struct drm_nvidia_grant_permissions_params *params = data;

    (void)dev;
    (void)file_priv;
    if (params->fd < 0 ||
        (params->type != NV_RS_DRM_PERMISSIONS_TYPE_MODESET &&
         params->type != NV_RS_DRM_PERMISSIONS_TYPE_SUB_OWNER))
        return -EINVAL;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_revoke_permissions(struct drm_device *dev, void *data,
                                        struct drm_file *file_priv)
{
    struct drm_nvidia_revoke_permissions_params *params = data;

    (void)dev;
    (void)file_priv;
    if (params->type != NV_RS_DRM_PERMISSIONS_TYPE_MODESET &&
        params->type != NV_RS_DRM_PERMISSIONS_TYPE_SUB_OWNER)
        return -EINVAL;
    return -EOPNOTSUPP;
}

static int nv_rs_drm_gem_import_userspace_memory(struct drm_device *dev, void *data,
                                                 struct drm_file *file_priv)
{
    struct drm_nvidia_gem_import_userspace_memory_params *p = data;
    struct nv_rs_drm_gem_object *nv_gem;
    struct mm_struct *mm = current->mm;
    struct page **pages;
    u64 pages_count_u64 = 0;
    unsigned long pages_count;
    unsigned long lock_limit;
    s64 new_pinned;
    long pinned;
    int ret;

    if (!mm)
        return -EINVAL;
    ret = nv_rs_drm_validate_gem_import_userspace(p->address, p->size, PAGE_SIZE, &pages_count_u64);
    if (ret)
        return ret;

    pages_count = (unsigned long)pages_count_u64;
    lock_limit = rlimit(RLIMIT_MEMLOCK) >> PAGE_SHIFT;
    new_pinned = atomic64_add_return(pages_count, &mm->pinned_vm);
    if (new_pinned > (s64)lock_limit && !capable(CAP_IPC_LOCK)) {
        atomic64_sub(pages_count, &mm->pinned_vm);
        return -ENOMEM;
    }

    pages = kvcalloc(pages_count, sizeof(*pages), GFP_KERNEL);
    if (!pages) {
        atomic64_sub(pages_count, &mm->pinned_vm);
        return -ENOMEM;
    }

    pinned = pin_user_pages_fast((unsigned long)p->address, pages_count,
                                 FOLL_WRITE | FOLL_LONGTERM, pages);
    if (pinned != (long)pages_count) {
        if (pinned > 0)
            unpin_user_pages(pages, (unsigned long)pinned);
        kvfree(pages);
        atomic64_sub(pages_count, &mm->pinned_vm);
        return pinned < 0 ? (int)pinned : -EFAULT;
    }

    nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
    if (!nv_gem) {
        unpin_user_pages(pages, pages_count);
        kvfree(pages);
        atomic64_sub(pages_count, &mm->pinned_vm);
        return -ENOMEM;
    }
    mmgrab(mm);
    mutex_init(&nv_gem->pages_lock);
    nv_gem->kind = NV_RS_GEM_KIND_USER_MEMORY;
    nv_gem->pages = pages;
    nv_gem->pages_count = pages_count;
    nv_gem->pinned_mm = mm;
    nv_gem->base.funcs = &nv_rs_drm_gem_funcs;
    drm_gem_private_object_init(dev, &nv_gem->base, (size_t)p->size);

    ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
    drm_gem_object_put(&nv_gem->base);
    return ret;
}

static int nv_rs_drm_gem_alloc_nvkms_memory(struct drm_device *dev, void *data,
                                            struct drm_file *file_priv)
{
    struct drm_nvidia_gem_alloc_nvkms_memory_params *p = data;
    struct nv_rs_drm_gem_object *nv_gem;
    u64 aligned_size = 0;
    int ret;

    ret = nv_rs_drm_validate_gem_alloc_nvkms(modeset ? 1 : 0, p->pad0, p->pad1,
                                             p->memory_size, PAGE_SIZE, &aligned_size);
    if (ret)
        return ret;

    nv_gem = kzalloc(sizeof(*nv_gem), GFP_KERNEL);
    if (!nv_gem)
        return -ENOMEM;

    mutex_init(&nv_gem->pages_lock);
    nv_gem->kind = NV_RS_GEM_KIND_NVKMS_MEMORY;
    nv_gem->block_linear = p->block_linear;
    nv_gem->compressible = 0;
    nv_gem->alloc_flags = p->flags;
    nv_gem->base.funcs = &nv_rs_drm_gem_funcs;

    ret = drm_gem_object_init(dev, &nv_gem->base, (size_t)aligned_size);
    if (ret) {
        mutex_destroy(&nv_gem->pages_lock);
        kfree(nv_gem);
        return ret;
    }

    p->compressible = 0;
    ret = drm_gem_handle_create(file_priv, &nv_gem->base, &p->handle);
    drm_gem_object_put(&nv_gem->base);
    return ret;
}

static int nv_rs_drm_eopnotsupp(struct drm_device *dev, void *data,
                                struct drm_file *file_priv)
{
    (void)dev;
    (void)data;
    (void)file_priv;
    return -EOPNOTSUPP;
}

static const struct drm_ioctl_desc nv_rs_drm_ioctls[] = {
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_CRTC_CRC32, nv_rs_drm_get_crtc_crc32,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IMPORT_NVKMS_MEMORY, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IMPORT_USERSPACE_MEMORY, nv_rs_drm_gem_import_userspace_memory,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_DEV_INFO, nv_rs_drm_get_dev_info,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_FENCE_SUPPORTED, nv_rs_drm_fence_supported,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_PRIME_FENCE_CONTEXT_CREATE, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_PRIME_FENCE_ATTACH, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_CLIENT_CAPABILITY, nv_rs_drm_get_client_capability,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_EXPORT_NVKMS_MEMORY, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_MAP_OFFSET, nv_rs_drm_gem_map_offset,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_ALLOC_NVKMS_MEMORY, nv_rs_drm_gem_alloc_nvkms_memory,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_CRTC_CRC32_V2, nv_rs_drm_get_crtc_crc32_v2,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_EXPORT_DMABUF_MEMORY, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GEM_IDENTIFY_OBJECT, nv_rs_drm_gem_identify_object,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_DMABUF_SUPPORTED, nv_rs_drm_dmabuf_supported,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_DPY_ID_FOR_CONNECTOR_ID, nv_rs_drm_get_dpy_id_for_connector_id,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_CONNECTOR_ID_FOR_DPY_ID, nv_rs_drm_get_connector_id_for_dpy_id,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GRANT_PERMISSIONS, nv_rs_drm_grant_permissions,
                      DRM_MASTER),
    DRM_IOCTL_DEF_DRV(NVIDIA_REVOKE_PERMISSIONS, nv_rs_drm_revoke_permissions,
                      DRM_MASTER),
    DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_CTX_CREATE, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_CREATE, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_WAIT, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_SEMSURF_FENCE_ATTACH, nv_rs_drm_eopnotsupp,
                      DRM_RENDER_ALLOW),
    DRM_IOCTL_DEF_DRV(NVIDIA_GET_DRM_FILE_UNIQUE_ID, nv_rs_drm_get_file_unique_id,
                      DRM_RENDER_ALLOW),
};

DEFINE_DRM_GEM_FOPS(nv_rs_drm_fops);

static struct drm_driver nv_rs_drm_driver = {
    .driver_features = DRIVER_GEM | DRIVER_RENDER | DRIVER_SYNCOBJ | DRIVER_SYNCOBJ_TIMELINE,
    .fops = &nv_rs_drm_fops,
    .ioctls = nv_rs_drm_ioctls,
    .num_ioctls = ARRAY_SIZE(nv_rs_drm_ioctls),
    .prime_handle_to_fd = drm_gem_prime_handle_to_fd,
    .prime_fd_to_handle = drm_gem_prime_fd_to_handle,
    .gem_prime_import_sg_table = nv_rs_drm_prime_import_sg_table,
    .name = "nvidia-drm",
    .desc = "nvdriver clean-room Rust DRM GEM/PRIME/Syncobj/KMS driver",
#if defined(NV_RS_HAVE_DRM_DRIVER_DATE) || (!defined(NV_RS_KBUILD_PROBED) && LINUX_VERSION_CODE < KERNEL_VERSION(6, 14, 0))
    .date = "20261201",
#endif
    .major = 1,
    .minor = 0,
    .patchlevel = 0,
};

static void nv_rs_drm_cleanup_slot(struct nv_rs_drm_slot *slot)
{
    if (slot->drm_dev) {
        drm_dev_unregister(slot->drm_dev);
        if (modeset)
            drm_mode_config_cleanup(slot->drm_dev);
        drm_dev_put(slot->drm_dev);
        slot->drm_dev = NULL;
    }
    if (slot->pdev) {
        platform_device_unregister(slot->pdev);
        slot->pdev = NULL;
    }
    if (slot->pci_dev) {
        pci_dev_put(slot->pci_dev);
        slot->pci_dev = NULL;
    }
    slot->gpu_id = 0;
}

static int nv_rs_drm_register_slot(struct nv_rs_drm_slot *slot, struct device *parent_dev)
{
    struct drm_device *ddev;
    int ret;

    ddev = drm_dev_alloc(&nv_rs_drm_driver, parent_dev);
    if (IS_ERR(ddev))
        return PTR_ERR(ddev);
    ddev->dev_private = slot;
    if (modeset)
        drm_mode_config_init(ddev);
    ret = drm_dev_register(ddev, 0);
    if (ret) {
        if (modeset)
            drm_mode_config_cleanup(ddev);
        drm_dev_put(ddev);
        return ret;
    }
    slot->drm_dev = ddev;
    return 0;
}

static int __init nv_rs_drm_init(void)
{
    struct pci_dev *pdev = NULL;
    unsigned int found_gpus = 0;
    int last_err = 0;
    int ret;

    if (modeset)
        nv_rs_drm_driver.driver_features |= DRIVER_MODESET | DRIVER_ATOMIC;

    /* Register a DRM GEM/PRIME render node (/dev/dri/renderD*) for every real
     * NVIDIA VGA or 3D-controller (including headless/mining P10x & CMP cards, #172). */
    while ((pdev = pci_get_device(PCI_VENDOR_ID_NVIDIA, PCI_ANY_ID, pdev)) != NULL) {
        struct nv_rs_drm_slot *slot;

        if (!nv_rs_drm_is_nvidia_gpu(pdev))
            continue;
        found_gpus++;
        if (nv_rs_drm_slot_count >= NV_RS_DRM_MAX_GPUS) {
            pci_dev_put(pdev);
            break;
        }
        slot = &nv_rs_drm_slots[nv_rs_drm_slot_count];
        slot->pci_dev = pci_dev_get(pdev);
        slot->gpu_id = nv_rs_drm_gpu_id_for_pci(pdev);
        ret = nv_rs_drm_register_slot(slot, &pdev->dev);
        if (ret) {
            last_err = ret;
            dev_warn(&pdev->dev,
                     "nvidia_rs_drm: failed to register DRM render node for gpu_id=0x%x: %d\n",
                     slot->gpu_id, ret);
            pci_dev_put(slot->pci_dev);
            slot->pci_dev = NULL;
            slot->gpu_id = 0;
            continue;
        }
        nv_rs_drm_slot_count++;
        dev_info(&pdev->dev,
                 "nvidia_rs_drm: registered DRM GEM/PRIME/Syncobj/KMS render node (modeset=%u fbdev=%u gpu_id=0x%x)\n",
                 modeset ? 1u : 0u, fbdev ? 1u : 0u, slot->gpu_id);
    }

    if (nv_rs_drm_slot_count == 0) {
        struct nv_rs_drm_slot *slot = &nv_rs_drm_slots[0];

        if (found_gpus > 0)
            return last_err ? last_err : -ENODEV;

        slot->pdev = platform_device_register_simple("nvidia-rs-drm", -1, NULL, 0);
        if (IS_ERR(slot->pdev)) {
            ret = PTR_ERR(slot->pdev);
            slot->pdev = NULL;
            return ret;
        }
        slot->gpu_id = 0;
        ret = nv_rs_drm_register_slot(slot, &slot->pdev->dev);
        if (ret) {
            platform_device_unregister(slot->pdev);
            slot->pdev = NULL;
            return ret;
        }
        nv_rs_drm_slot_count = 1;
        pr_info("nvidia_rs_drm: registered fallback platform DRM GEM/PRIME/Syncobj/KMS node (modeset=%u fbdev=%u)\n",
                modeset ? 1u : 0u, fbdev ? 1u : 0u);
    }
    return 0;
}

static void __exit nv_rs_drm_exit(void)
{
    unsigned int i;

    for (i = 0; i < nv_rs_drm_slot_count; i++)
        nv_rs_drm_cleanup_slot(&nv_rs_drm_slots[i]);
    nv_rs_drm_slot_count = 0;
    pr_info("nvidia_rs_drm: unloaded\n");
}

module_init(nv_rs_drm_init);
module_exit(nv_rs_drm_exit);
MODULE_LICENSE("Dual MIT/GPL");
MODULE_DESCRIPTION("nvdriver DRM GEM/PRIME/Syncobj/KMS module");
#if defined(NV_RS_HAVE_MODULE_IMPORT_NS_STR) || LINUX_VERSION_CODE >= KERNEL_VERSION(6, 13, 0)
MODULE_IMPORT_NS("DMA_BUF");
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 16, 0) || defined(RHEL_RELEASE_CODE)
MODULE_IMPORT_NS(DMA_BUF);
#endif
