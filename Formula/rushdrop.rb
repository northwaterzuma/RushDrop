class Rushdrop < Formula
  desc "Fast native Rust + egui download manager with video floating bar and AI-agent CLI/MCP"
  homepage "https://github.com/northwaterzuma/RushDrop"
  version "0.9.3"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.9.3/rushdrop-macos-arm64-portable.tar.gz"
      sha256 "e92fb2647f4cfbc089efd189eb54dbe9ffa69f3c475a102578f7fb9d1e90e43d"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/northwaterzuma/RushDrop/releases/download/v0.9.3/rushdrop-linux-x86_64-portable.tar.gz"
      sha256 "ed649b45878233a238364ccf1d801ed07ee70721e6f66a0f3e95bb9efddd36cc"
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
