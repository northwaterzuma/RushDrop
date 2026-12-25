class Rushdrop < Formula
  desc "Fast native Rust + egui download manager with video floating bar and AI-agent CLI/MCP"
  homepage "https://github.com/northwaterzuma/RushDrop"
  version "0.9.1"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.9.1/rushdrop-macos-arm64-portable.tar.gz"
      sha256 "cb5074161ea642941f139516671691f65708b90860dff0349edf2f84e1555eca"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.9.1/rushdrop-linux-x86_64-portable.tar.gz"
      sha256 "c1593353abdf2f9c5c3c75299ddce2ee6d97031b3f64ed83467a3724985ac016"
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
