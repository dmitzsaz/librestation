// Thin C ABI over the TFLite Micro audio frontend, configured exactly like microWakeWord's
// training features (pymicro-features): 30 ms windows every 10 ms, 40 mel channels
// 125-7500 Hz, noise reduction, PCAN, log scale.
#include <cstdlib>
#include <cstring>
extern "C" {
#include "tensorflow/lite/experimental/microfrontend/lib/frontend.h"
#include "tensorflow/lite/experimental/microfrontend/lib/frontend_util.h"
}

struct MwwFrontend {
  FrontendConfig cfg;
  FrontendState st;
};

static void init_cfg(FrontendConfig *cfg) {
  cfg->window.size_ms = 30;
  cfg->window.step_size_ms = 10;
  cfg->filterbank.num_channels = 40;
  cfg->filterbank.lower_band_limit = 125.0f;
  cfg->filterbank.upper_band_limit = 7500.0f;
  cfg->noise_reduction.smoothing_bits = 10;
  cfg->noise_reduction.even_smoothing = 0.025f;
  cfg->noise_reduction.odd_smoothing = 0.06f;
  cfg->noise_reduction.min_signal_remaining = 0.05f;
  cfg->pcan_gain_control.enable_pcan = 1;
  cfg->pcan_gain_control.strength = 0.95f;
  cfg->pcan_gain_control.offset = 80.0f;
  cfg->pcan_gain_control.gain_bits = 21;
  cfg->log_scale.enable_log = 1;
  cfg->log_scale.scale_shift = 6;
}

extern "C" {

void *mww_frontend_new(void) {
  MwwFrontend *h = (MwwFrontend *)calloc(1, sizeof(MwwFrontend));
  if (!h) return nullptr;
  init_cfg(&h->cfg);
  if (!FrontendPopulateState(&h->cfg, &h->st, 16000)) {
    free(h);
    return nullptr;
  }
  return h;
}

// Feeds up to `n` samples; returns the number of features written to `out` (0 or 40) and the
// samples consumed in `*used`.
int mww_frontend_process(void *p, const int16_t *samples, size_t n, size_t *used, uint16_t *out) {
  MwwFrontend *h = (MwwFrontend *)p;
  FrontendOutput fo = FrontendProcessSamples(&h->st, samples, n, used);
  if (fo.size == 0) return 0;
  memcpy(out, fo.values, fo.size * sizeof(uint16_t));
  return (int)fo.size;
}

void mww_frontend_reset(void *p) {
  MwwFrontend *h = (MwwFrontend *)p;
  FrontendFreeStateContents(&h->st);
  FrontendPopulateState(&h->cfg, &h->st, 16000);
}

void mww_frontend_free(void *p) {
  MwwFrontend *h = (MwwFrontend *)p;
  if (!h) return;
  FrontendFreeStateContents(&h->st);
  free(h);
}
}
