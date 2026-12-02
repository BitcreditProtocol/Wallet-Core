Pod::Spec.new do |s|
  s.name             = 'bcr_wallet_push'
  s.version          = '0.0.1'
  s.summary          = 'Trustworthy push preview for the iOS Notification Service Extension.'
  s.homepage         = 'http://example.com'
  s.license          = { :file => '../LICENSE' }
  s.author           = { 'Your Company' => 'email@example.com' }
  s.source           = { :path => '.' }
  s.platform         = :ios, '11.0'
  s.source_files     = 'push/bcr_wallet_push.{h,c}'
  s.public_header_files = 'push/bcr_wallet_push.h'
  s.static_framework = true
  s.script_phase = {
    :name => 'Build bcr-wallet-push preview library',
    :script => 'export PATH="$HOME/.cargo/bin:$PATH"; bash "$PODS_TARGET_SRCROOT/build_preview.sh" ios',
    :execution_position => :before_compile,
    :input_files => %w[
      build_preview.sh ../Cargo.toml ../Cargo.lock ../crates/bcr-wallet-push/Cargo.toml
      ../crates/bcr-wallet-push/src/lib.rs ../crates/bcr-wallet-push/src/ffi.rs
      ../crates/bcr-wallet-push/src/payload.rs ../crates/bcr-wallet-push/src/preview.rs
    ].map { |f| "${PODS_TARGET_SRCROOT}/#{f}" },
    :output_files => ['${PODS_TARGET_SRCROOT}/../target/ios-preview/${PLATFORM_NAME}/libbcr_wallet_push.a'],
  }
  s.pod_target_xcconfig = {
    'OTHER_LDFLAGS[sdk=iphoneos*]' => '-force_load "${PODS_TARGET_SRCROOT}/../target/ios-preview/iphoneos/libbcr_wallet_push.a"',
    'OTHER_LDFLAGS[sdk=iphonesimulator*]' => '-force_load "${PODS_TARGET_SRCROOT}/../target/ios-preview/iphonesimulator/libbcr_wallet_push.a"',
  }
  libs = File.expand_path('../../target/ios-preview', __FILE__)
  s.user_target_xcconfig = {
    'OTHER_LDFLAGS[sdk=iphoneos*]' => "-force_load \"#{libs}/iphoneos/libbcr_wallet_push.a\"",
    'OTHER_LDFLAGS[sdk=iphonesimulator*]' => "-force_load \"#{libs}/iphonesimulator/libbcr_wallet_push.a\"",
  }
end
