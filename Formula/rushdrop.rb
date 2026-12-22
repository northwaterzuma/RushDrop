class Rushdrop < Formula
  desc "Fast native Rust + egui download manager with video floating bar and AI-agent CLI/MCP"
  homepage "https://github.com/northwaterzuma/RushDrop"
  version "0.8.0"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.8.0/rushdrop-macos-arm64-portable.tar.gz"
      sha256 "f0a00eb87c5e54451293a8bd439923a0e449d38c6db55f399693b0d11c669d8a"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.8.0/rushdrop-linux-x86_64-portable.tar.gz"
      sha256 "770194a97640337cc4c83af47fbc46a15148c6242981de131336013d3b6853cb"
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
