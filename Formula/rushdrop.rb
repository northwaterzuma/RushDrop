class Rushdrop < Formula
  desc "Fast native Rust + egui download manager with video floating bar and AI-agent CLI/MCP"
  homepage "https://github.com/northwaterzuma/RushDrop"
  version "0.9.2"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.9.2/rushdrop-macos-arm64-portable.tar.gz"
      sha256 "f86820072e1bff39419ec8ef41a7c00baf11cad887695aacd7c830d744925e83"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.9.2/rushdrop-linux-x86_64-portable.tar.gz"
      sha256 "30c9cccb8d6ecc562dfe5cda9b74c382e10a42e491e670b97e1dc2f801835833"
    end
  end

  def install
    libexec.install Dir["*"]
    %w[rushdrop rushdrop-cli rushdrop-mcp rushdrop-nmhost].each do |bin_name|
      bin.write_exec_script libexec/bin_name
    end
  end

  def caveats
    <<~EOS
      Launch `rushdrop` once to register com.rushdrop.bridge and sync the MV3 browser extension into:
        macOS: ~/Library/Application Support/RushDrop/extension
        Linux: $XDG_DATA_HOME/rushdrop/extension (default ~/.local/share/rushdrop/extension)
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/rushdrop-cli --version")
  end
end
