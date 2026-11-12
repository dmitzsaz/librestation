fn main() {
    let lib = "csrc/tensorflow/lite/experimental/microfrontend/lib";
    let mut b = cc::Build::new();
    b.cpp(true)
        .flag_if_supported("-std=c++17")
        .define("FIXED_POINT", "16")
        .include("csrc")
        .include("csrc/kissfft")
        .warnings(false);
    for f in [
        "kiss_fft_int16.cc",
        "fft.cc",
        "fft_util.cc",
        "filterbank.cc",
        "filterbank_util.cc",
        "frontend.cc",
        "frontend_util.cc",
        "log_lut.cc",
        "log_scale.cc",
        "log_scale_util.cc",
        "noise_reduction.cc",
        "noise_reduction_util.cc",
        "pcan_gain_control.cc",
        "pcan_gain_control_util.cc",
        "window.cc",
        "window_util.cc",
    ] {
        b.file(format!("{lib}/{f}"));
    }
    b.file("csrc/kissfft/kiss_fft.cc")
        .file("csrc/kissfft/tools/kiss_fftr.cc")
        .file("csrc/mww_frontend.cc");
    b.compile("mwwfrontend");
    println!("cargo:rerun-if-changed=csrc");
}
