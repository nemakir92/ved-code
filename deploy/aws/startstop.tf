# Your private start page: a tiny Lambda function at a secret address that starts or stops the
# server and shows when V-max is ready. Only someone with the link (in `terraform output`) can use it.

data "archive_file" "startstop" {
  type        = "zip"
  source_file = "${path.module}/lambda/startstop.py"
  output_path = "${path.module}/.build/startstop.zip"
}

data "aws_iam_policy_document" "lambda_trust" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["lambda.amazonaws.com"]
    }
  }
}

resource "aws_iam_role" "startstop" {
  name               = "${local.id}-startstop"
  assume_role_policy = data.aws_iam_policy_document.lambda_trust.json
}

resource "aws_iam_role_policy_attachment" "startstop_logs" {
  role       = aws_iam_role.startstop.name
  policy_arn = "arn:aws:iam::aws:policy/service-role/AWSLambdaBasicExecutionRole"
}

data "aws_iam_policy_document" "startstop" {
  statement {
    actions   = ["ec2:StartInstances", "ec2:StopInstances"]
    resources = [aws_instance.server.arn]
  }
  statement {
    actions   = ["ec2:DescribeInstances"]
    resources = ["*"]
  }
}

resource "aws_iam_role_policy" "startstop" {
  role   = aws_iam_role.startstop.id
  policy = data.aws_iam_policy_document.startstop.json
}

resource "aws_lambda_function" "startstop" {
  function_name    = "${local.id}-startstop"
  role             = aws_iam_role.startstop.arn
  runtime          = "python3.12"
  architectures    = ["arm64"]
  handler          = "startstop.handler"
  filename         = data.archive_file.startstop.output_path
  source_code_hash = data.archive_file.startstop.output_base64sha256
  timeout          = 15
  memory_size      = 128
  environment {
    variables = {
      INSTANCE_ID = aws_instance.server.id
      START_KEY   = random_password.start_key.result
      VMAX_URL     = local.public_url
    }
  }
}

resource "aws_lambda_function_url" "startstop" {
  function_name      = aws_lambda_function.startstop.function_name
  authorization_type = "NONE" # the page checks the secret key itself
}

resource "aws_lambda_permission" "startstop_url" {
  statement_id           = "public-url"
  action                 = "lambda:InvokeFunctionUrl"
  function_name          = aws_lambda_function.startstop.function_name
  principal              = "*"
  function_url_auth_type = "NONE"
}

resource "aws_lambda_permission" "startstop_invoke" {
  statement_id  = "public-url-invoke"
  action        = "lambda:InvokeFunction"
  function_name = aws_lambda_function.startstop.function_name
  principal     = "*"
}

resource "aws_cloudwatch_log_group" "startstop" {
  name              = "/aws/lambda/${aws_lambda_function.startstop.function_name}"
  retention_in_days = 30
}
