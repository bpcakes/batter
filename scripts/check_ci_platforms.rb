# Identify Windows runners in workflow job labels and their local matrix values.
require "yaml"

def runner_labels(job)
  runner = job["runs-on"]
  labels = Array(runner.is_a?(Hash) ? runner["labels"] : runner)
  matrix = job.dig("strategy", "matrix")
  return labels unless matrix.is_a?(Hash)

  labels.flat_map do |label|
    axes = label.to_s.scan(/\bmatrix\.([\w-]+)((?:\.[\w-]+)*)/i)
    [label] + axes.flat_map do |axis, nested|
      values = Array(matrix[axis]) + Array(matrix["include"]).filter_map { |row| row[axis] }
      nested.split(".").reject(&:empty?).each do |key|
        values = values.filter_map { |item| item[key] if item.is_a?(Hash) }
      end
      values.flatten
    end
  end
end

def windows_jobs(workflow)
  workflow.fetch("jobs").filter_map do |name, job|
    labels = runner_labels(job)
    name if labels.any? { |label| label.to_s.match?(/(?:\A|['"])windows(?:-[\w.-]+)?(?:\z|['"])/i) }
  end
end

if __FILE__ == $PROGRAM_NAME
  files = Dir[File.expand_path("../.github/workflows/*.{yml,yaml}", __dir__)]
  failures = files.flat_map do |file|
    windows_jobs(YAML.safe_load_file(file, aliases: true)).map { |job| "#{file}: #{job} selects a Windows runner" }
  end
  abort failures.join("\n") unless failures.empty?
  puts "Verified runner labels in #{files.length} workflows"
end
