// Same build identity as the ba CLI and ba-daemon: BA_BUILD_COMMIT and BA_BUILD_DATE.
// A daemon that reports another build (or none) is reported to the model, never blocked.
include!("../ba-cli/build.rs");
