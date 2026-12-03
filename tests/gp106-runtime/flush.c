/* Reuse the actual C DMA adapter and the existing controlled OS fixture. */
#define nv_rs_dma_unmap fixture_flush_unmap_inner
#define nv_rs_dma_release fixture_flush_release_inner
#include "../dma-mock/ffi.c"
#undef nv_rs_dma_unmap
#undef nv_rs_dma_release
static unsigned flush_unmap_failures, flush_release_failures;
void fixture_flush_address(u64 address) { mock_address = address; }
void fixture_flush_fail_unmap(unsigned n) { flush_unmap_failures = n; }
void fixture_flush_fail_release(unsigned n) { flush_release_failures = n; }
int nv_rs_dma_unmap(struct nv_rs_dma_context *ctx,
                    const struct nv_rs_dma_backing *b,
                    const struct nv_rs_dma_mapping *m)
{
    if (flush_unmap_failures) { --flush_unmap_failures; return -EIO; }
    return fixture_flush_unmap_inner(ctx, b, m);
}
int nv_rs_dma_release(struct nv_rs_dma_context *ctx,
                      const struct nv_rs_dma_backing *b)
{
    if (flush_release_failures) { --flush_release_failures; return -EIO; }
    return fixture_flush_release_inner(ctx, b);
}
