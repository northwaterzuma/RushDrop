class Rushdrop < Formula
  desc "Fast native Rust + egui download manager with video floating bar and AI-agent CLI/MCP"
  homepage "https://github.com/northwaterzuma/RushDrop"
  version "0.7.6"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.7.6/rushdrop-macos-arm64-portable.tar.gz"
      sha256 "0209c8fe676f23bfb6cb713d3fe23319cb08333d0750354cd1f22839d53fc26d"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.7.6/rushdrop-linux-x86_64-portable.tar.gz"
      sha256 "9f45f83412a3497de4e7a7665ad8a6797f3888c57b3a3376fa02dac6d4139978"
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
