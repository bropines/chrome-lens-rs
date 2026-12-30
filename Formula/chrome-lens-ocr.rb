class ChromeLensOcr < Formula
  desc "Fast standalone Google Lens OCR, translation, and ShareX daemon in Rust"
  homepage "https://github.com/bropines/chrome-lens-rs"
  version "0.7.0"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/bropines/chrome-lens-rs/releases/download/v0.7.0/chrome_lens_ocr-v0.7.0-aarch64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    else
      url "https://github.com/bropines/chrome-lens-rs/releases/download/v0.7.0/chrome_lens_ocr-v0.7.0-x86_64-apple-darwin.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/bropines/chrome-lens-rs/releases/download/v0.7.0/chrome_lens_ocr-v0.7.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    else
      url "https://github.com/bropines/chrome-lens-rs/releases/download/v0.7.0/chrome_lens_ocr-v0.7.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
    end
  end

  def install
    bin.install "chrome_lens_ocr"
  end

  def caveats
    <<~EOS
      To run the local HTTP daemon at login:
        chrome_lens_ocr service install
    EOS
  end

  test do
    assert_match "chrome_lens_ocr #{version}", shell_output("#{bin}/chrome_lens_ocr version")
  end
end
