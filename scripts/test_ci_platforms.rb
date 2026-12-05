require "minitest/autorun"
require_relative "check_ci_platforms"

class CiPlatformsTest < Minitest::Test
  def test_checks_only_labels_used_by_a_job
    jobs = {
      "direct" => {"runs-on" => "windows-2025"},
      "group" => {"runs-on" => {"group" => "builders", "labels" => ["self-hosted", "Windows"]}},
      "matrix" => {"runs-on" => '${{ matrix.os }}', "strategy" => {"matrix" => {
        "os" => ["ubuntu-latest"], "include" => [{"os" => "windows-latest"}]
      }}},
      "nested" => {"runs-on" => '${{ matrix.runner.label }}', "strategy" => {"matrix" => {
        "runner" => [{"label" => "windows-2022"}]
      }}},
      "expression" => {"runs-on" => %q(${{ inputs.preview && 'windows-latest' || 'ubuntu-latest' }})},
      "unix" => {"runs-on" => "macos-latest", "strategy" => {"matrix" => {"sample" => ["windows"]}}},
      "reusable" => {"uses" => "./.github/workflows/build.yml"}
    }
    assert_equal %w[direct group matrix nested expression], windows_jobs({"jobs" => jobs})
  end
end
